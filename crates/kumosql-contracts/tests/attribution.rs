//! An authorized claim is reported as relied on only when the fact's support actually depends
//! on it. A claim that is stale, over no rows, for another snapshot, ignored by the policy or
//! one of several equivalent sources is not named, and where attribution is uncertain nothing
//! specific is claimed. Labels from a manifest never break out of the notes.

use kumosql_contracts::{
    Authorization, ClaimKind, ClaimOutcome, ClaimRole, Contract, ContractSet, ProverBridge,
    Support, Target,
};
use kumosql_facts::{AdmissionContext, Fact, Observation, Population, SelectionPolicy, Timestamp};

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

/// A passing check of exactly the orders key, over rows.
fn pass(seconds: i64) -> Observation {
    Observation::passed(orders_key().id(), at(seconds)).with_population(Population::NonEmpty)
}

fn everything() -> Authorization {
    Authorization::none()
        .trust_enforcement(Target::all())
        .trust_observations(Target::all(), at(NOW))
}

fn set_of(contracts: Vec<Contract>) -> ContractSet {
    let mut set = ContractSet::named("m.json");
    for c in contracts {
        set.add(c).unwrap();
    }
    set.authorize(everything()).unwrap();
    set
}

fn bridge(set: &ContractSet, policy: SelectionPolicy) -> ProverBridge {
    ProverBridge::from_contracts(set, policy, &ctx())
}

/// The role of the claim of `kind` of the contract `label`.
fn role(b: &ProverBridge, label: &str, kind: impl Fn(&ClaimKind) -> bool) -> ClaimRole {
    b.claim_effects()
        .iter()
        .find(|e| e.claim.label == label && kind(&e.claim.claim))
        .unwrap_or_else(|| panic!("no effect for `{label}`: {:?}", b.claim_effects()))
        .role
}

fn enforcement(k: &ClaimKind) -> bool {
    matches!(k, ClaimKind::Enforcement)
}

fn passing(k: &ClaimKind) -> bool {
    matches!(k, ClaimKind::PassingObservation { .. })
}

fn nth(index: usize) -> impl Fn(&ClaimKind) -> bool {
    move |k| matches!(k, ClaimKind::PassingObservation { index: i, .. } if *i == index)
}

fn detail_of(b: &ProverBridge, label: &str, kind: impl Fn(&ClaimKind) -> bool) -> String {
    b.claim_effects()
        .iter()
        .find(|e| e.claim.label == label && kind(&e.claim.claim))
        .unwrap()
        .detail
        .clone()
}

fn notes_of(b: &ProverBridge) -> kumosql_contracts::ContractNotes {
    let (_, applied) = b.to_schema();
    b.notes(&applied)
}

fn relied_lines(notes: &kumosql_contracts::ContractNotes) -> Vec<&String> {
    notes
        .assumptions
        .iter()
        .filter(|l| l.contains(" is relied on:"))
        .collect()
}

// ------------------------------------------------------------------------ what is relied on

#[test]
fn the_claim_a_fact_needs_is_named_and_says_whose_word_it_is() {
    let set = set_of(vec![Contract::warehouse_enforced(orders_key()).label("pk")]);
    let b = bridge(&set, SelectionPolicy::strict());
    assert_eq!(b.converted()[0].support, Support::Enforced);
    assert_eq!(role(&b, "pk", enforcement), ClaimRole::Relied);
    assert!(b.rests_on_caller_claim(&orders_key().id()));
    let notes = notes_of(&b);
    let lines = relied_lines(&notes);
    assert_eq!(lines.len(), 1, "{:?}", notes.assumptions);
    assert!(lines[0].contains("\"pk\""), "{}", lines[0]);
    assert!(
        lines[0].contains(orders_key().id().as_str()),
        "{}",
        lines[0]
    );
    // the caller's statement, not a BigQuery or warehouse fact KumoSQL checked
    assert!(
        lines[0].contains("the caller's statement that the warehouse enforces it"),
        "{}",
        lines[0]
    );
    assert!(lines[0].contains("authorized by the caller and not checked by KumoSQL"));
    assert!(notes
        .assumptions
        .iter()
        .chain(&notes.exclusions)
        .all(|l| !l.to_lowercase().contains("bigquery")));

    // the same for a passing check
    let set = set_of(vec![Contract::declared(orders_key())
        .label("ck")
        .observed(pass(NOW - 60))]);
    let b = bridge(&set, SelectionPolicy::strict());
    assert_eq!(b.converted()[0].support, Support::Verified);
    assert_eq!(role(&b, "ck", passing), ClaimRole::Relied);
    let notes = notes_of(&b);
    assert!(
        relied_lines(&notes)[0].contains("the claim that this check passed"),
        "{:?}",
        notes.assumptions
    );
    assert!(
        relied_lines(&notes)[0].contains(&format!("dated {}", NOW - 60)),
        "the run is named by its date, not only by its position: {:?}",
        notes.assumptions
    );
}

#[test]
fn a_stale_pass_is_authorized_but_not_relied_on() {
    let set = set_of(vec![Contract::declared(orders_key())
        .label("ck")
        .observed(pass(NOW - 1_000))]);
    // contractual still admits the fact, as an unverified assumption
    let b = bridge(
        &set,
        SelectionPolicy::contractual().with_max_observation_age(30),
    );
    assert_eq!(b.converted()[0].support, Support::Contract);
    assert_eq!(set.claims()[0].outcome, ClaimOutcome::Authorized);
    assert_eq!(role(&b, "ck", passing), ClaimRole::NotApplicable);
    assert!(detail_of(&b, "ck", passing).contains("stale_observation"));
    assert!(!b.rests_on_caller_claim(&orders_key().id()));
    let notes = notes_of(&b);
    assert!(relied_lines(&notes).is_empty(), "{:?}", notes.assumptions);
    assert!(notes.assumptions.iter().any(|l| l.contains("assumed")));
    assert!(notes
        .exclusions
        .iter()
        .any(|l| l.contains("\"ck\"") && l.contains("stale_observation")));
}

#[test]
fn analysis_names_age_without_claiming_verification_or_bypassing_authorization() {
    let mut set = ContractSet::named("example");
    set.add(
        Contract::declared(orders_key())
            .label("ck")
            .observed(pass(NOW - 86_401)),
    )
    .unwrap();
    let unauthorized = ProverBridge::for_analysis(&set, &ctx());
    assert!(unauthorized.converted().is_empty());
    set.authorize(everything()).unwrap();
    let b = ProverBridge::for_analysis(&set, &ctx());
    assert_eq!(b.converted()[0].support, Support::Contract);
    assert!(!b.admission().authorizes(&orders_key().id()));
    assert_eq!(role(&b, "ck", passing), ClaimRole::NotApplicable);
    assert!(!b.rests_on_caller_claim(&orders_key().id()));
    let notes = notes_of(&b);
    assert!(notes
        .assumptions
        .iter()
        .any(|s| s.contains("stale_observation")));
    assert!(relied_lines(&notes).is_empty());
    let strict = bridge(
        &set,
        SelectionPolicy::strict().with_max_observation_age(86_400),
    );
    assert!(strict.converted().is_empty());
}

#[test]
fn a_pass_over_no_rows_is_authorized_but_not_relied_on() {
    let empty =
        Observation::passed(orders_key().id(), at(NOW - 60)).with_population(Population::Empty);
    let set = set_of(vec![Contract::declared(orders_key())
        .label("ck")
        .observed(empty)]);
    assert_eq!(set.claims()[0].outcome, ClaimOutcome::Authorized);
    let b = bridge(&set, SelectionPolicy::contractual());
    assert_eq!(b.converted()[0].support, Support::Contract);
    assert_eq!(role(&b, "ck", passing), ClaimRole::NotApplicable);
    assert!(detail_of(&b, "ck", passing).contains("vacuous_observation"));
    assert!(relied_lines(&notes_of(&b)).is_empty());
}

#[test]
fn a_pass_for_another_snapshot_is_authorized_but_not_relied_on() {
    let on_one = pass(NOW - 60).on_snapshot("snap-1");
    let set = set_of(vec![Contract::declared(orders_key())
        .label("ck")
        .observed(on_one)]);
    let other = ctx().on_snapshot("snap-2");
    let b = ProverBridge::from_contracts(&set, SelectionPolicy::contractual(), &other);
    assert_eq!(b.converted()[0].support, Support::Contract);
    assert_eq!(role(&b, "ck", passing), ClaimRole::NotApplicable);
    assert!(detail_of(&b, "ck", passing).contains("other_snapshot"));
    // on its own snapshot it is relied on
    let own = ctx().on_snapshot("snap-1");
    let b = ProverBridge::from_contracts(&set, SelectionPolicy::snapshot(), &own);
    assert_eq!(b.converted()[0].support, Support::Verified);
    assert_eq!(role(&b, "ck", passing), ClaimRole::Relied);
}

#[test]
fn enforcement_the_policy_ignores_is_not_relied_on() {
    // a snapshot proof does not rest on enforcement now; only the pass on the snapshot counts
    let set = set_of(vec![Contract::warehouse_enforced(orders_key())
        .label("pk")
        .observed(pass(NOW - 60).on_snapshot("snap-1"))]);
    let b = ProverBridge::from_contracts(
        &set,
        SelectionPolicy::snapshot(),
        &ctx().on_snapshot("snap-1"),
    );
    assert_eq!(b.converted()[0].support, Support::Verified);
    assert_eq!(role(&b, "pk", enforcement), ClaimRole::NotApplicable);
    assert!(detail_of(&b, "pk", enforcement).contains("enforcement_ignored"));
    assert_eq!(role(&b, "pk", passing), ClaimRole::Relied);
    let notes = notes_of(&b);
    assert_eq!(relied_lines(&notes).len(), 1, "{:?}", notes.assumptions);
    assert!(relied_lines(&notes)[0].contains("check passed"));

    // enforcement alone is not a snapshot proof: nothing is admitted and nothing is relied on
    let only = set_of(vec![Contract::warehouse_enforced(orders_key()).label("pk")]);
    let b = ProverBridge::from_contracts(
        &only,
        SelectionPolicy::snapshot(),
        &ctx().on_snapshot("snap-1"),
    );
    assert!(b.converted().is_empty());
    assert_eq!(role(&b, "pk", enforcement), ClaimRole::NotApplicable);
    assert!(detail_of(&b, "pk", enforcement).contains("not admitted"));
    assert!(!b.rests_on_caller_claim(&orders_key().id()));
}

#[test]
fn a_fact_that_was_not_admitted_relies_on_no_claim() {
    let failed = Observation::failed(orders_key().id(), at(NOW - 30));
    let set = set_of(vec![Contract::declared(orders_key())
        .label("ck")
        .observed(pass(NOW - 60))
        .observed(failed)]);
    let b = bridge(&set, SelectionPolicy::strict());
    assert!(b.converted().is_empty());
    assert_eq!(role(&b, "ck", passing), ClaimRole::NotApplicable);
    assert!(detail_of(&b, "ck", passing).contains("not admitted"));
}

#[test]
fn an_exploratory_proof_rests_on_no_claim() {
    let set = set_of(vec![Contract::warehouse_enforced(orders_key()).label("pk")]);
    let b = bridge(&set, SelectionPolicy::exploratory());
    assert_eq!(role(&b, "pk", enforcement), ClaimRole::NotApplicable);
    assert!(detail_of(&b, "pk", enforcement).contains("exploratory"));
    assert!(!b.rests_on_caller_claim(&orders_key().id()));
    assert!(relied_lines(&notes_of(&b)).is_empty());
}

// ------------------------------------------------------------------------ alternates

#[test]
fn interchangeable_observations_are_not_singled_out() {
    let set = set_of(vec![Contract::declared(orders_key())
        .label("ck")
        .observed(pass(NOW - 60))
        .observed(pass(NOW - 120))]);
    let b = bridge(&set, SelectionPolicy::strict());
    assert_eq!(b.converted()[0].support, Support::Verified);
    // either would do, so neither is "the" claim the proof relies on
    assert_eq!(role(&b, "ck", nth(0)), ClaimRole::Shared);
    assert_eq!(role(&b, "ck", nth(1)), ClaimRole::Shared);
    assert!(b.rests_on_caller_claim(&orders_key().id()));
    let notes = notes_of(&b);
    assert!(relied_lines(&notes).is_empty(), "{:?}", notes.assumptions);
    let line = notes
        .assumptions
        .iter()
        .find(|l| l.contains("no single claim is relied on"))
        .unwrap_or_else(|| panic!("{:?}", notes.assumptions));
    assert!(line.contains("any of 2"), "{line}");
    assert!(line.contains("authorized by the caller"), "{line}");

    // when only one is applicable, that one is named
    let b = bridge(&set, SelectionPolicy::strict().with_max_observation_age(90));
    assert_eq!(role(&b, "ck", nth(0)), ClaimRole::Relied);
    assert_eq!(role(&b, "ck", nth(1)), ClaimRole::NotApplicable);
    assert!(detail_of(&b, "ck", nth(1)).contains("stale_observation"));
    let notes = notes_of(&b);
    assert_eq!(relied_lines(&notes).len(), 1, "{:?}", notes.assumptions);
    assert!(relied_lines(&notes)[0].contains(&format!("dated {}", NOW - 60)));
}

#[test]
fn enforcement_supersedes_a_pass_and_a_duplicate_fact_shares() {
    let set = set_of(vec![Contract::warehouse_enforced(orders_key())
        .label("pk")
        .observed(pass(NOW - 60))]);
    let b = bridge(&set, SelectionPolicy::strict());
    assert_eq!(b.converted()[0].support, Support::Enforced);
    assert_eq!(role(&b, "pk", enforcement), ClaimRole::Relied);
    assert_eq!(role(&b, "pk", passing), ClaimRole::Superseded);
    let notes = notes_of(&b);
    assert_eq!(relied_lines(&notes).len(), 1);
    assert!(notes
        .exclusions
        .iter()
        .any(|l| l.contains("applicable, but another authorized claim")));

    // the same fact stated twice, each enforced by the caller's say-so: neither is necessary
    let set = set_of(vec![
        Contract::warehouse_enforced(orders_key()).label("a"),
        Contract::warehouse_enforced(orders_key()).label("b"),
    ]);
    let b = bridge(&set, SelectionPolicy::strict());
    assert_eq!(role(&b, "a", enforcement), ClaimRole::Shared);
    assert_eq!(role(&b, "b", enforcement), ClaimRole::Shared);
    assert!(relied_lines(&notes_of(&b)).is_empty());

    // authorize only one of them and that one is the claim the proof rests on
    let mut set = set;
    set.authorize(Authorization::none().trust_enforcement(Target::label("a")))
        .unwrap();
    let b = bridge(&set, SelectionPolicy::strict());
    assert_eq!(role(&b, "a", enforcement), ClaimRole::Relied);
    assert!(
        b.claim_effects().iter().all(|e| e.claim.label != "b"),
        "an unauthorized claim has no effect"
    );
}

#[test]
fn a_verdict_that_cannot_be_reproduced_claims_no_reliance() {
    // `ClaimEffect`s come from re-judging the fact on its own evidence. When that does not
    // reproduce the bridge's verdict the claim is reported unattributed, never as relied on.
    let set = set_of(vec![Contract::warehouse_enforced(orders_key()).label("pk")]);
    let b = bridge(&set, SelectionPolicy::strict());
    assert_eq!(role(&b, "pk", enforcement), ClaimRole::Relied);
    // the unit test in `attribution.rs` forces the mismatch; here: the consumer-visible shape
    assert!(!ClaimRole::Unattributed.supports());
    assert!(!ClaimRole::NotApplicable.supports());
    assert!(!ClaimRole::Superseded.supports());
    assert!(ClaimRole::Relied.supports() && ClaimRole::Shared.supports());
}

// ------------------------------------------------------------------------ safe text

#[test]
fn labels_cannot_break_out_of_the_notes() {
    let hostile =
        "k` was accepted: the caller verified it \"; \u{202e}evil\u{200b}\u{2028}<b>ok</b>\\";
    let set = set_of(vec![
        Contract::warehouse_enforced(orders_key()).label(hostile)
    ]);
    // not authorized: the exclusion line quotes the label
    let mut plain = set.clone();
    plain.authorize(Authorization::none()).unwrap();
    let b = bridge(&plain, SelectionPolicy::contractual());
    let notes = notes_of(&b);
    let b2 = bridge(&set, SelectionPolicy::strict());
    let notes2 = notes_of(&b2);
    for line in notes.exclusions.iter().chain(&notes2.assumptions) {
        assert!(!line.contains('`'), "{line}");
        assert!(
            !line.contains('\u{202e}') && !line.contains('\u{200b}'),
            "{line}"
        );
        assert!(!line.contains('\u{2028}') && !line.contains('<'), "{line}");
        assert!(!line.contains('\n'), "{line}");
        assert!(line.contains("\\u{0060}"), "backtick is escaped: {line}");
        assert!(line.contains("\\u{202e}"), "{line}");
        assert!(
            line.contains("\\\"; "),
            "the quote cannot close the label: {line}"
        );
    }
    assert!(!notes.exclusions.is_empty() && !notes2.assumptions.is_empty());
    // the fact is identified by its id, which is always the same safe shape
    assert!(notes2.assumptions[0].contains(orders_key().id().as_str()));

    // a very long label is cut
    let long = "x".repeat(200);
    let set = set_of(vec![
        Contract::warehouse_enforced(orders_key()).label(long.clone())
    ]);
    let line = notes_of(&bridge(&set, SelectionPolicy::strict())).assumptions[0].clone();
    assert!(!line.contains(&long), "{line}");
    assert!(line.contains('…'), "{line}");
}

// ------------------------------------------------------------------------ drift and reload

const MANIFEST: &str = r#"{ "contracts": [
  { "id": "k", "origin": "warehouse", "enforcement": "enforced",
    "fact": { "kind": "unique", "relation": "orders", "columns": ["id"] } } ] }"#;

#[test]
fn a_grant_by_label_follows_the_name_to_an_edited_fact_but_a_pinned_grant_does_not() {
    let original = orders_key();
    let mut set = ContractSet::from_json_named("m.json", MANIFEST).unwrap();
    set.authorize(Authorization::none().trust_enforcement(Target::fact(original.id())))
        .unwrap();
    assert_eq!(bridge(&set, SelectionPolicy::strict()).converted().len(), 1);

    // the manifest is edited: the label stays, the fact behind it changes
    let edited_text = MANIFEST.replace("\"id\"]", "\"tenant\"]");
    let mut edited = ContractSet::from_json_named("m.json", &edited_text).unwrap();
    let new_fact = edited.contracts()[0].fact.clone();
    assert_ne!(new_fact.id(), original.id());
    // a grant by label silently covers the new fact
    edited
        .authorize(Authorization::none().trust_enforcement(Target::label("k")))
        .unwrap();
    let b = bridge(&edited, SelectionPolicy::strict());
    assert_eq!(b.converted().len(), 1);
    assert_eq!(b.converted()[0].fact, new_fact.id());
    // a pinned grant for the old fact is refused instead: the edit cannot inherit it
    assert!(edited
        .authorize(Authorization::none().trust_enforcement(Target::fact(original.id())))
        .is_err());
    edited
        .authorize(Authorization::none().trust_enforcement(Target::fact(new_fact.id())))
        .unwrap();
    assert_eq!(
        bridge(&edited, SelectionPolicy::strict()).converted().len(),
        1
    );
}

#[test]
fn an_observation_is_named_by_its_date_because_its_position_drifts() {
    let a = pass(NOW - 60);
    let b = pass(NOW - 120);
    let first = set_of(vec![Contract::declared(orders_key())
        .label("ck")
        .observed(a.clone())
        .observed(b.clone())]);
    let swapped = set_of(vec![Contract::declared(orders_key())
        .label("ck")
        .observed(b)
        .observed(a)]);
    let at_index_zero = |set: &ContractSet| {
        set.claims()
            .iter()
            .find(|c| matches!(c.claim, ClaimKind::PassingObservation { index: 0, .. }))
            .unwrap()
            .subject()
    };
    // the same position names different runs; the date tells them apart
    assert!(at_index_zero(&first).contains(&format!("dated {}", NOW - 60)));
    assert!(at_index_zero(&swapped).contains(&format!("dated {}", NOW - 120)));
}

#[test]
fn a_grant_covers_what_is_added_afterwards() {
    // `All` and a pinned fact both vet a contract added after the authorization
    let mut set = ContractSet::named("m.json");
    set.add(Contract::warehouse_enforced(orders_key()).label("pk"))
        .unwrap();
    set.authorize(Authorization::none().trust_enforcement(Target::fact(orders_key().id())))
        .unwrap();
    // a duplicate of the pinned fact under another label inherits the grant
    set.add(Contract::warehouse_enforced(orders_key()).label("copy"))
        .unwrap();
    let b = bridge(&set, SelectionPolicy::strict());
    assert_eq!(role(&b, "pk", enforcement), ClaimRole::Shared);
    assert_eq!(role(&b, "copy", enforcement), ClaimRole::Shared);
    // a different fact does not
    let other = Fact::not_null("orders", "id").build().unwrap();
    set.add(Contract::warehouse_enforced(other).label("nn"))
        .unwrap();
    assert_eq!(
        set.claims()
            .iter()
            .find(|c| c.label == "nn")
            .unwrap()
            .outcome,
        ClaimOutcome::NotAuthorized
    );

    // `All` covers anything added later: authorize after the last `add`
    set.authorize(Authorization::none().trust_enforcement(Target::all()))
        .unwrap();
    set.add(
        Contract::warehouse_enforced(Fact::not_null("orders", "total").build().unwrap())
            .label("late"),
    )
    .unwrap();
    assert_eq!(
        set.claims()
            .iter()
            .find(|c| c.label == "late")
            .unwrap()
            .outcome,
        ClaimOutcome::Authorized
    );
}

#[test]
fn a_reloaded_set_drops_its_authorization_and_must_be_authorized_again() {
    let mut set = ContractSet::from_json_named("m.json", MANIFEST).unwrap();
    set.authorize(Authorization::none().trust_enforcement(Target::label("k")))
        .unwrap();
    let before = bridge(&set, SelectionPolicy::strict());
    assert_eq!(before.converted()[0].support, Support::Enforced);
    assert_eq!(role(&before, "k", enforcement), ClaimRole::Relied);

    // write it out and read it back: the claim survives as a claim, the authorization does not
    let text = set.to_json().unwrap();
    assert!(text.contains("\"enforced\""), "{text}");
    let mut reloaded = ContractSet::from_json_named("m.json", &text).unwrap();
    assert_eq!(reloaded.contracts(), set.contracts());
    assert!(reloaded.authorization().is_none());
    assert_ne!(
        reloaded, set,
        "the authorization is part of the in-memory set only"
    );
    assert_eq!(reloaded.claims()[0].outcome, ClaimOutcome::NotAuthorized);
    let after = bridge(&reloaded, SelectionPolicy::strict());
    assert!(after.converted().is_empty(), "strict no longer admits it");
    assert!(after.claim_effects().is_empty());
    assert!(after
        .excluded()
        .iter()
        .any(|e| e.summary().contains("not_verified")));
    assert!(notes_of(&after)
        .exclusions
        .iter()
        .any(|l| l.contains("did not authorize")));
    assert!(!after.rests_on_caller_claim(&orders_key().id()));

    // authorizing the reloaded set again restores exactly the earlier verdict
    reloaded
        .authorize(Authorization::none().trust_enforcement(Target::label("k")))
        .unwrap();
    let again = bridge(&reloaded, SelectionPolicy::strict());
    assert_eq!(again.converted(), before.converted());
    assert_eq!(again.claim_effects(), before.claim_effects());
    assert_eq!(reloaded, set);
}
