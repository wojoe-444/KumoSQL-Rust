//! Admission policies, evidence handling, inherited assumptions, alternate support, stale,
//! mismatched and failed evidence, snapshots, cycles and explanations.

use kumosql_facts::{
    admit, col, lit, AdmissionContext, AssumptionKind, Evidence, EvidenceTable, Fact, FactGraph,
    FactId, GraphError, Observation, Population, Predicate, ReasonCode, SelectionPolicy, Status,
    Timestamp,
};

fn nn(c: &str) -> Fact {
    Fact::not_null("t", c).build().unwrap()
}

fn conjunction(columns: &[&str]) -> Fact {
    Fact::row_predicate(
        "t",
        Predicate::all(columns.iter().map(|c| Predicate::is_not_null(col(*c)))),
    )
    .build()
    .unwrap()
}

fn t(s: i64) -> Timestamp {
    Timestamp::from_unix_seconds(s)
}

fn codes(report: &kumosql_facts::AdmissionReport, id: &FactId) -> Vec<ReasonCode> {
    report
        .decision(id)
        .unwrap()
        .reasons
        .iter()
        .map(|r| r.code)
        .collect()
}

/// One given fact with the given evidence records.
fn one(evidence: Vec<Evidence>) -> (FactGraph, EvidenceTable, FactId) {
    let mut g = FactGraph::new();
    let mut table = EvidenceTable::new();
    let f = nn("a");
    let id = g.assume(f.clone()).unwrap();
    for e in evidence {
        table.attach_to(&f, e).unwrap();
    }
    (g, table, id)
}

fn run(
    g: &FactGraph,
    e: &EvidenceTable,
    policy: SelectionPolicy,
    ctx: &AdmissionContext,
) -> kumosql_facts::AdmissionReport {
    admit(g, e, policy, ctx)
}

#[test]
fn strict_needs_enforcement_or_verification() {
    let ctx = AdmissionContext::new();
    let (g, e, id) = one(vec![Evidence::declared("manifest")]);
    let r = run(&g, &e, SelectionPolicy::strict(), &ctx);
    assert_eq!(r.decision(&id).unwrap().status, Status::Excluded);
    assert_eq!(codes(&r, &id), vec![ReasonCode::NotVerified]);

    let (g, e, id) = one(vec![Evidence::warehouse_enforced("REQUIRED column")]);
    let r = run(&g, &e, SelectionPolicy::strict(), &ctx);
    assert!(r.authorizes(&id));
    assert_eq!(codes(&r, &id), vec![ReasonCode::AdmittedEnforced]);

    let f = nn("a");
    let (g, e, id) = one(vec![Evidence::asserted("assertion").observed(
        Observation::passed(f.id(), t(100)).with_population(Population::NonEmpty),
    )]);
    let r = run(&g, &e, SelectionPolicy::strict(), &ctx);
    assert!(r.authorizes(&id));
    assert_eq!(codes(&r, &id), vec![ReasonCode::AdmittedVerified]);
}

#[test]
fn contractual_admits_a_live_declaration_as_an_assumption() {
    let (g, e, id) = one(vec![Evidence::declared("manifest")]);
    let r = run(
        &g,
        &e,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    );
    let d = r.decision(&id).unwrap();
    assert_eq!(d.status, Status::Admitted);
    assert!(!r.authorizes(&id), "a bare declaration never authorizes");
    assert_eq!(d.conditions.len(), 1);
    assert_eq!(d.conditions[0].assumptions[0].fact, id);
    assert_eq!(
        d.conditions[0].assumptions[0].kinds,
        vec![AssumptionKind::Unverified]
    );
    assert_eq!(codes(&r, &id), vec![ReasonCode::AdmittedContract]);
}

#[test]
fn active_assertions_assume_a_live_assertion_passes_and_nothing_more() {
    let ctx = AdmissionContext::new();
    let policy = SelectionPolicy::active_assertions();
    // an enabled assertion: admitted, conditional on the unverified claim, never authorized
    let (g, e, id) = one(vec![Evidence::asserted("definitions/orders_unique.sqlx")]);
    let r = run(&g, &e, policy, &ctx);
    let d = r.decision(&id).unwrap();
    assert_eq!(d.status, Status::Admitted);
    assert!(
        !r.authorizes(&id),
        "an assumed assertion is not a verification"
    );
    assert_eq!(
        d.conditions[0].assumptions[0].kinds,
        vec![AssumptionKind::Unverified]
    );
    assert_eq!(codes(&r, &id), vec![ReasonCode::AdmittedContract]);

    // a declaration alone is not an assertion: excluded as under strict
    let (g, e, id) = one(vec![Evidence::declared("manifest")]);
    let r = run(&g, &e, policy, &ctx);
    assert_eq!(r.decision(&id).unwrap().status, Status::Excluded);
    assert_eq!(codes(&r, &id), vec![ReasonCode::NotVerified]);

    // a disabled assertion checks nothing
    let (g, e, id) = one(vec![Evidence::asserted("off").disabled()]);
    let r = run(&g, &e, policy, &ctx);
    assert_eq!(r.decision(&id).unwrap().status, Status::Excluded);
    assert!(codes(&r, &id).contains(&ReasonCode::Disabled));

    // a failed check of the fact excludes it, whatever else holds
    let f = nn("a");
    let (g, e, id) = one(vec![
        Evidence::asserted("assertion").observed(Observation::failed(f.id(), t(100)))
    ]);
    let r = run(&g, &e, policy, &ctx);
    assert_eq!(r.decision(&id).unwrap().status, Status::Excluded);
    assert!(codes(&r, &id).contains(&ReasonCode::FailedCheck));

    // a fresh, non-vacuous pass is a verification as under strict
    let (g, e, id) = one(vec![Evidence::asserted("assertion").observed(
        Observation::passed(f.id(), t(100)).with_population(Population::NonEmpty),
    )]);
    let r = run(&g, &e, policy, &ctx);
    assert!(r.authorizes(&id));
    assert_eq!(codes(&r, &id), vec![ReasonCode::AdmittedVerified]);
}

#[test]
fn derived_facts_inherit_every_outstanding_assumption() {
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let (a, b, c) = (nn("a"), nn("b"), nn("c"));
    let ia = g.assume(a.clone()).unwrap();
    let ib = g.assume(b.clone()).unwrap();
    let ic = g.assume(c.clone()).unwrap();
    e.attach_to(&a, Evidence::declared("a")).unwrap();
    e.attach_to(&b, Evidence::declared("b")).unwrap();
    e.attach_to(&c, Evidence::warehouse_enforced("c")).unwrap();
    let d1 = g
        .derive(
            conjunction(&["a", "b", "c"]),
            "rule",
            [ia.clone(), ib.clone(), ic],
        )
        .unwrap();
    let d2 = g
        .derive(conjunction(&["a", "b"]), "rule2", [d1.clone()])
        .unwrap();

    let r = run(
        &g,
        &e,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    );
    for id in [&d1, &d2] {
        let conds = r.conditions(id).unwrap();
        assert_eq!(conds.len(), 1);
        let assumed: Vec<&FactId> = conds[0].assumptions.iter().map(|a| &a.fact).collect();
        assert_eq!(
            assumed.len(),
            2,
            "both declarations, not the enforced premise"
        );
        assert!(assumed.contains(&&ia) && assumed.contains(&&ib));
        assert!(!r.authorizes(id));
    }
    // Under strict the declared premises are excluded, so nothing downstream is admitted.
    let r = run(&g, &e, SelectionPolicy::strict(), &AdmissionContext::new());
    assert_eq!(r.decision(&d1).unwrap().status, Status::Excluded);
    assert!(codes(&r, &d1).contains(&ReasonCode::NoSupportedDerivation));
}

#[test]
fn alternate_support_paths_survive_and_stay_separate() {
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let (a, b, goal) = (
        conjunction(&["a", "goal"]),
        conjunction(&["b", "goal"]),
        nn("goal"),
    );
    let ia = g.assume(a.clone()).unwrap();
    let ib = g.assume(b.clone()).unwrap();
    e.attach_to(&a, Evidence::declared("a")).unwrap();
    e.attach_to(&b, Evidence::declared("b")).unwrap();
    let ig = g.derive(goal.clone(), "via_a", [ia.clone()]).unwrap();
    g.derive(goal, "via_b", [ib.clone()]).unwrap();

    let ctx = AdmissionContext::new();
    let r = run(&g, &e, SelectionPolicy::contractual(), &ctx);
    let conds = r.conditions(&ig).unwrap();
    assert_eq!(conds.len(), 2, "two incomparable alternatives");
    assert!(conds.iter().all(|c| c.assumptions.len() == 1));

    // Switch one source off: the other path still supports the goal, conditioned on its premise.
    e.disable_label("a");
    let r = run(&g, &e, SelectionPolicy::contractual(), &ctx);
    let d = r.decision(&ig).unwrap();
    assert_eq!(d.status, Status::Admitted);
    assert_eq!(d.conditions.len(), 1);
    assert_eq!(d.conditions[0].assumptions[0].fact, ib);
    assert_eq!(r.decision(&ia).unwrap().status, Status::Excluded);
    assert!(codes(&r, &ia).contains(&ReasonCode::Disabled));

    // Switch both off: the goal is lost.
    e.disable_label("b");
    let r = run(&g, &e, SelectionPolicy::contractual(), &ctx);
    assert_eq!(r.decision(&ig).unwrap().status, Status::Excluded);
}

#[test]
fn an_unconditional_alternative_beats_conditional_ones() {
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let (a, b, goal) = (
        conjunction(&["a", "goal"]),
        conjunction(&["b", "goal"]),
        nn("goal"),
    );
    let ia = g.assume(a.clone()).unwrap();
    let ib = g.assume(b.clone()).unwrap();
    e.attach_to(&a, Evidence::declared("a")).unwrap();
    e.attach_to(&b, Evidence::warehouse_enforced("b")).unwrap();
    let ig = g.derive(goal.clone(), "via_a", [ia]).unwrap();
    g.derive(goal, "via_b", [ib]).unwrap();
    let r = run(
        &g,
        &e,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    );
    assert!(r.authorizes(&ig));
    assert_eq!(r.conditions(&ig).unwrap().len(), 1, "supersets are dropped");
}

#[test]
fn disabled_failed_expired_and_mismatched_evidence_never_authorizes() {
    let f = nn("a");
    let other = nn("zzz");
    let ctx = AdmissionContext::new().at(t(1_000));
    let cases: Vec<(&str, Evidence, ReasonCode)> = vec![
        (
            "disabled",
            Evidence::warehouse_enforced("w").disabled(),
            ReasonCode::Disabled,
        ),
        (
            "failed",
            Evidence::warehouse_enforced("w").observed(Observation::failed(f.id(), t(900))),
            ReasonCode::FailedCheck,
        ),
        (
            "expired",
            Evidence::warehouse_enforced("w").expiring_at(t(1_000)),
            ReasonCode::Expired,
        ),
        (
            "mismatched",
            Evidence::declared("w").observed(Observation::passed(other.id(), t(900))),
            ReasonCode::MismatchedCheck,
        ),
        (
            "hypothesis",
            Evidence::hypothesis("w"),
            ReasonCode::Hypothesis,
        ),
    ];
    for (name, ev, expected) in cases {
        for policy in [
            SelectionPolicy::strict(),
            SelectionPolicy::contractual(),
            SelectionPolicy::snapshot(),
        ] {
            let (g, e, id) = one(vec![ev.clone()]);
            let r = run(&g, &e, policy, &ctx.clone().on_snapshot("s1"));
            assert_eq!(
                r.decision(&id).unwrap().status,
                if name == "mismatched" && policy.kind == kumosql_facts::PolicyKind::Contractual {
                    Status::Admitted
                } else {
                    Status::Excluded
                },
                "{name} under {policy:?}"
            );
            assert!(!r.authorizes(&id), "{name} under {policy:?}");
            assert!(
                codes(&r, &id).contains(&expected),
                "{name}: {:?}",
                codes(&r, &id)
            );
        }
    }
}

#[test]
fn a_failed_check_beats_every_other_record_and_every_policy() {
    let f = nn("a");
    let (g, e, id) = one(vec![
        Evidence::warehouse_enforced("w"),
        Evidence::asserted("assertion").observed(Observation::failed(f.id(), t(5))),
    ]);
    for policy in [
        SelectionPolicy::strict(),
        SelectionPolicy::contractual(),
        SelectionPolicy::exploratory(),
    ] {
        let r = run(&g, &e, policy, &AdmissionContext::new());
        assert_eq!(
            r.decision(&id).unwrap().status,
            Status::Excluded,
            "{policy:?}"
        );
        assert!(codes(&r, &id).contains(&ReasonCode::FailedCheck));
    }
}

#[test]
fn a_mismatched_check_is_reported_and_leaves_a_declaration_conditional() {
    // The check verified a different (here: stronger-looking, narrower) scope.
    let narrower = Fact::not_null("t", "a")
        .filter(Predicate::eq(col("status"), lit("active")))
        .build()
        .unwrap();
    assert_ne!(narrower.id(), nn("a").id());
    let (g, e, id) = one(vec![
        Evidence::asserted("active-only").observed(Observation::passed(narrower.id(), t(10)))
    ]);
    let r = run(&g, &e, SelectionPolicy::strict(), &AdmissionContext::new());
    assert_eq!(r.decision(&id).unwrap().status, Status::Excluded);
    let reason = r
        .decision(&id)
        .unwrap()
        .reasons
        .iter()
        .find(|x| x.code == ReasonCode::MismatchedCheck)
        .expect("mismatch is named");
    assert_eq!(reason.facts, vec![narrower.id()]);

    let r = run(
        &g,
        &e,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    );
    let d = r.decision(&id).unwrap();
    assert_eq!(d.status, Status::Admitted);
    assert!(d.conditions[0].assumptions[0]
        .kinds
        .contains(&AssumptionKind::ObservationMismatch));
}

#[test]
fn analysis_only_relaxes_age_and_never_authorizes_a_stale_pass() {
    let pass = Observation::passed(nn("a").id(), t(100))
        .with_population(Population::NonEmpty)
        .on_snapshot("s");
    let record = Evidence::asserted("check").observed(pass.clone());
    let policy = SelectionPolicy::default();
    let ctx = AdmissionContext::new().on_snapshot("s").at(t(86_501));
    let (g, e, id) = one(vec![record.clone()]);
    let stale = run(&g, &e, policy, &ctx);
    assert_eq!(stale.decision(&id).unwrap().status, Status::Admitted);
    assert!(!stale.authorizes(&id));
    assert!(codes(&stale, &id).contains(&ReasonCode::StaleObservation));
    assert!(stale.conditions(&id).unwrap()[0].assumptions[0]
        .kinds
        .contains(&AssumptionKind::StaleObservation));
    assert!(run(&g, &e, policy, &ctx.clone().at(t(86_500))).authorizes(&id));
    for invalid in [
        AdmissionContext::new(),
        ctx.clone().at(t(99)),
        ctx.clone().on_snapshot("different"),
    ] {
        assert!(run(&g, &e, policy, &invalid).excluded().contains(&id));
    }
    for invalid in [
        record.clone().disabled(),
        record.clone().expiring_at(t(200)),
        Evidence::hypothesis("guess").observed(pass.clone()),
        Evidence::declared("unchecked"),
        Evidence::asserted("empty").observed(pass.clone().with_population(Population::Empty)),
        Evidence::asserted("unknown").observed(pass.clone().with_population(Population::Unknown)),
        Evidence::asserted("other").observed(
            Observation::passed(nn("b").id(), t(100))
                .with_population(Population::NonEmpty)
                .on_snapshot("s"),
        ),
        record
            .clone()
            .observed(Observation::failed(id.clone(), t(101))),
    ] {
        let (g, e, id) = one(vec![invalid]);
        assert!(run(&g, &e, policy, &ctx).excluded().contains(&id));
    }
    let (g, e, id) = one(vec![
        record,
        Evidence::asserted("new").observed(
            Observation::passed(id.clone(), t(86_500))
                .with_population(Population::NonEmpty)
                .on_snapshot("s"),
        ),
    ]);
    assert!(run(&g, &e, policy, &ctx).authorizes(&id));
}

#[test]
fn stale_evidence_and_missing_clock() {
    let f = nn("a");
    let (g, e, id) = one(vec![Evidence::asserted("assertion").observed(
        Observation::passed(f.id(), t(100)).with_population(Population::NonEmpty),
    )]);
    let policy = SelectionPolicy::strict().with_max_observation_age(60);

    let fresh = run(&g, &e, policy, &AdmissionContext::new().at(t(150)));
    assert!(fresh.authorizes(&id));

    let stale = run(&g, &e, policy, &AdmissionContext::new().at(t(161)));
    assert_eq!(stale.decision(&id).unwrap().status, Status::Excluded);
    assert!(codes(&stale, &id).contains(&ReasonCode::StaleObservation));

    let no_clock = run(&g, &e, policy, &AdmissionContext::new());
    assert!(codes(&no_clock, &id).contains(&ReasonCode::FreshnessUnknown));
    assert!(!no_clock.authorizes(&id));

    let future = run(&g, &e, policy, &AdmissionContext::new().at(t(50)));
    assert!(codes(&future, &id).contains(&ReasonCode::FreshnessUnknown));

    // Contractual keeps the claim but names the staleness as an assumption.
    let contractual = SelectionPolicy::contractual().with_max_observation_age(60);
    let r = run(&g, &e, contractual, &AdmissionContext::new().at(t(500)));
    let d = r.decision(&id).unwrap();
    assert_eq!(d.status, Status::Admitted);
    let kinds = &d.conditions[0].assumptions[0].kinds;
    assert!(kinds.contains(&AssumptionKind::StaleObservation));
    assert!(kinds.contains(&AssumptionKind::Unverified));
}

#[test]
fn expiry_needs_a_clock_and_is_loud_under_exploration() {
    let (g, e, id) = one(vec![Evidence::declared("old").expiring_at(t(10))]);
    let r = run(
        &g,
        &e,
        SelectionPolicy::contractual(),
        &AdmissionContext::new().at(t(9)),
    );
    assert_eq!(r.decision(&id).unwrap().status, Status::Admitted);
    let r = run(
        &g,
        &e,
        SelectionPolicy::contractual(),
        &AdmissionContext::new().at(t(10)),
    );
    assert_eq!(r.decision(&id).unwrap().status, Status::Excluded);
    let r = run(
        &g,
        &e,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    );
    assert!(codes(&r, &id).contains(&ReasonCode::FreshnessUnknown));

    let r = run(
        &g,
        &e,
        SelectionPolicy::exploratory(),
        &AdmissionContext::new().at(t(99)),
    );
    let d = r.decision(&id).unwrap();
    assert_eq!(d.status, Status::Admitted);
    assert!(d.conditions[0].assumptions[0]
        .kinds
        .contains(&AssumptionKind::Expired));
    assert!(!r.authorizes(&id), "exploratory results never authorize");
}

#[test]
fn snapshot_policy_needs_a_matching_snapshot() {
    let f = nn("a");
    let obs = |s: &str| {
        Observation::passed(f.id(), t(10))
            .with_population(Population::NonEmpty)
            .on_snapshot(s)
    };
    let (g, e, id) = one(vec![Evidence::asserted("a").observed(obs("snap-1"))]);
    let policy = SelectionPolicy::snapshot();

    let ok = run(
        &g,
        &e,
        policy,
        &AdmissionContext::new().on_snapshot("snap-1"),
    );
    assert!(ok.authorizes(&id));
    assert_eq!(ok.snapshot.as_ref().unwrap().as_str(), "snap-1");

    let wrong = run(
        &g,
        &e,
        policy,
        &AdmissionContext::new().on_snapshot("snap-2"),
    );
    assert_eq!(wrong.decision(&id).unwrap().status, Status::Excluded);
    assert!(codes(&wrong, &id).contains(&ReasonCode::OtherSnapshot));

    let none = run(&g, &e, policy, &AdmissionContext::new());
    assert!(codes(&none, &id).contains(&ReasonCode::SnapshotRequired));

    // Strict with a pinned snapshot also refuses a check from another snapshot.
    let strict = run(
        &g,
        &e,
        SelectionPolicy::strict(),
        &AdmissionContext::new().on_snapshot("snap-2"),
    );
    assert_eq!(strict.decision(&id).unwrap().status, Status::Excluded);

    // Enforcement now does not speak for a past snapshot.
    let (g, e, id) = one(vec![Evidence::warehouse_enforced("w")]);
    let r = run(
        &g,
        &e,
        policy,
        &AdmissionContext::new().on_snapshot("snap-1"),
    );
    assert_eq!(r.decision(&id).unwrap().status, Status::Excluded);
    assert!(codes(&r, &id).contains(&ReasonCode::EnforcementIgnored));
}

#[test]
fn a_failure_on_another_snapshot_only_matters_outside_the_snapshot_policy() {
    let f = nn("a");
    let (g, e, id) = one(vec![Evidence::asserted("a")
        .observed(
            Observation::passed(f.id(), t(10))
                .with_population(Population::NonEmpty)
                .on_snapshot("new"),
        )
        .observed(Observation::failed(f.id(), t(5)).on_snapshot("old"))]);
    let ctx = AdmissionContext::new().on_snapshot("new");
    let r = run(&g, &e, SelectionPolicy::snapshot(), &ctx);
    assert!(r.authorizes(&id));
    assert!(codes(&r, &id).contains(&ReasonCode::OtherSnapshot));
    let r = run(&g, &e, SelectionPolicy::strict(), &ctx);
    assert_eq!(r.decision(&id).unwrap().status, Status::Excluded);
    assert!(codes(&r, &id).contains(&ReasonCode::FailedCheck));
}

#[test]
fn a_pass_over_no_rows_is_not_verification() {
    let f = nn("a");
    let (g, e, id) = one(vec![Evidence::asserted("a").observed(
        Observation::passed(f.id(), t(10)).with_population(Population::Empty),
    )]);
    let r = run(&g, &e, SelectionPolicy::strict(), &AdmissionContext::new());
    assert_eq!(r.decision(&id).unwrap().status, Status::Excluded);
    assert!(codes(&r, &id).contains(&ReasonCode::VacuousObservation));
    let r = run(
        &g,
        &e,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    );
    assert!(r.decision(&id).unwrap().conditions[0].assumptions[0]
        .kinds
        .contains(&AssumptionKind::VacuousObservation));
}

#[test]
fn inconclusive_checks_prove_nothing() {
    let f = nn("a");
    let (g, e, id) = one(vec![
        Evidence::asserted("a").observed(Observation::inconclusive(f.id(), t(10)))
    ]);
    let r = run(&g, &e, SelectionPolicy::strict(), &AdmissionContext::new());
    assert!(codes(&r, &id).contains(&ReasonCode::InconclusiveCheck));
    assert_eq!(r.decision(&id).unwrap().status, Status::Excluded);
}

#[test]
fn hypotheses_only_appear_in_exploration() {
    let (g, e, id) = one(vec![Evidence::hypothesis("suggested by abduction")]);
    for p in [
        SelectionPolicy::strict(),
        SelectionPolicy::contractual(),
        SelectionPolicy::snapshot(),
    ] {
        let r = run(&g, &e, p, &AdmissionContext::new().on_snapshot("s"));
        assert_eq!(r.decision(&id).unwrap().status, Status::Excluded);
    }
    let r = run(
        &g,
        &e,
        SelectionPolicy::exploratory(),
        &AdmissionContext::new(),
    );
    let d = r.decision(&id).unwrap();
    assert_eq!(d.status, Status::Admitted);
    assert!(d.conditions[0].assumptions[0]
        .kinds
        .contains(&AssumptionKind::Hypothesis));
    assert!(!r.authorizes(&id));
}

#[test]
fn a_hypothesis_stays_a_hypothesis_even_when_a_check_passes() {
    let f = nn("a");
    let (g, e, id) = one(vec![
        Evidence::hypothesis("h").observed(Observation::passed(f.id(), t(1)))
    ]);
    let r = run(
        &g,
        &e,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    );
    assert_eq!(r.decision(&id).unwrap().status, Status::Excluded);
}

#[test]
fn exploration_admits_unevidenced_facts_but_not_disabled_ones() {
    let (g, e, id) = one(vec![]);
    let r = run(
        &g,
        &e,
        SelectionPolicy::exploratory(),
        &AdmissionContext::new(),
    );
    assert!(r.decision(&id).unwrap().conditions[0].assumptions[0]
        .kinds
        .contains(&AssumptionKind::NoEvidence));
    let r = run(
        &g,
        &e,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    );
    assert_eq!(codes(&r, &id), vec![ReasonCode::NoEvidence]);
    let (g, e, id) = one(vec![Evidence::declared("x").disabled()]);
    let r = run(
        &g,
        &e,
        SelectionPolicy::exploratory(),
        &AdmissionContext::new(),
    );
    assert_eq!(r.decision(&id).unwrap().status, Status::Excluded);
}

#[test]
fn circular_justification_never_looks_like_support() {
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let (x, y) = (nn("x"), conjunction(&["x"]));
    let ix = g.assume(x.clone()).unwrap();
    let iy = g.derive(y.clone(), "x_gives_y", [ix.clone()]).unwrap();
    // x has failed its check; y cannot vouch for it in return.
    e.attach_to(
        &x,
        Evidence::asserted("x").observed(Observation::failed(ix.clone(), t(1))),
    )
    .unwrap();
    let err = g.derive(x, "y_gives_x", [iy.clone()]).unwrap_err();
    assert!(matches!(err, GraphError::CircularSupport { .. }));
    let r = run(
        &g,
        &e,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    );
    assert_eq!(r.decision(&ix).unwrap().status, Status::Excluded);
    assert_eq!(r.decision(&iy).unwrap().status, Status::Excluded);
    assert!(r.admitted().is_empty());
}

#[test]
fn a_failed_premise_removes_the_conclusion_unless_another_path_holds() {
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let (a, b, goal) = (
        conjunction(&["a", "goal"]),
        conjunction(&["b", "goal"]),
        nn("goal"),
    );
    let ia = g.assume(a.clone()).unwrap();
    let ib = g.assume(b.clone()).unwrap();
    e.attach_to(
        &a,
        Evidence::asserted("a").observed(Observation::failed(ia.clone(), t(1))),
    )
    .unwrap();
    e.attach_to(&b, Evidence::warehouse_enforced("b")).unwrap();
    let only_a = g.derive(goal, "needs_a", [ia.clone()]).unwrap();
    let r = run(
        &g,
        &e,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    );
    assert_eq!(r.decision(&only_a).unwrap().status, Status::Excluded);
    assert_eq!(
        r.decision(&only_a)
            .unwrap()
            .reasons
            .iter()
            .find(|x| x.code == ReasonCode::NoSupportedDerivation)
            .unwrap()
            .facts,
        vec![ia]
    );
    g.derive(nn("goal"), "needs_b", [ib]).unwrap();
    let r = run(
        &g,
        &e,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    );
    assert!(r.authorizes(&only_a));
}

#[test]
fn evidence_is_not_part_of_identity_and_unused_evidence_is_reported() {
    let f = nn("a");
    let before = f.id();
    let mut e = EvidenceTable::new();
    e.attach_to(&f, Evidence::declared("x")).unwrap();
    assert_eq!(f.id(), before);

    let mut g = FactGraph::new();
    let premise = g.assume(nn("p")).unwrap();
    let derived = g.derive(nn("d"), "r", [premise]).unwrap();
    e.attach(derived.clone(), Evidence::declared("on a derived fact"))
        .unwrap();
    let r = run(
        &g,
        &e,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    );
    assert!(r.unused_evidence.contains(&derived));
    assert!(r.unused_evidence.contains(&before));
}

#[test]
fn explanations_say_why_each_premise_was_admitted_or_excluded() {
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let (a, b, goal) = (
        conjunction(&["a", "goal"]),
        conjunction(&["b", "goal"]),
        nn("goal"),
    );
    let ia = g.assume(a.clone()).unwrap();
    let ib = g.assume(b.clone()).unwrap();
    e.attach_to(&a, Evidence::warehouse_enforced("not-null-a"))
        .unwrap();
    e.attach_to(&b, Evidence::declared("old-contract").expiring_at(t(5)))
        .unwrap();
    let ig = g.derive(goal, "combine", [ia, ib]).unwrap();
    let r = run(
        &g,
        &e,
        SelectionPolicy::contractual(),
        &AdmissionContext::new().at(t(10)),
    );
    let x = r.explain(&g, &ig).unwrap();
    let text = x.render();
    assert!(text.contains("policy: contractual"), "{text}");
    assert!(text.contains("admitted_enforced"), "{text}");
    assert!(text.contains("expired"), "{text}");
    assert!(text.contains("EXCLUDED"), "{text}");
    assert!(text.contains("no_supported_derivation"), "{text}");
    assert!(text.contains("(derivation not admitted)"), "{text}");
    assert_eq!(text, r.explain(&g, &ig).unwrap().render(), "deterministic");
    assert!(matches!(
        r.explain(&g, &FactId::new("fact1:nope")),
        Err(GraphError::UnknownFact(_))
    ));
}

#[test]
fn explanation_names_inherited_assumptions() {
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let a = nn("a");
    let ia = g.assume(a.clone()).unwrap();
    e.attach_to(&a, Evidence::declared("contract")).unwrap();
    let id = g.derive(conjunction(&["a"]), "rule", [ia]).unwrap();
    let r = run(
        &g,
        &e,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    );
    let text = r.explain(&g, &id).unwrap().render();
    assert!(
        text.contains("assumes (alternative 1): [1] (Unverified)"),
        "{text}"
    );
}

#[test]
fn many_alternatives_are_capped_without_losing_soundness() {
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let mut mids = Vec::new();
    for k in 0..6 {
        let (p, q) = (
            conjunction(&[&format!("p{k}"), &format!("m{k}")]),
            conjunction(&[&format!("q{k}"), &format!("m{k}")]),
        );
        let ip = g.assume(p.clone()).unwrap();
        let iq = g.assume(q.clone()).unwrap();
        e.attach_to(&p, Evidence::declared("c")).unwrap();
        e.attach_to(&q, Evidence::declared("c")).unwrap();
        let m = nn(&format!("m{k}"));
        let im = g.derive(m.clone(), "via_p", [ip]).unwrap();
        g.derive(m, "via_q", [iq]).unwrap();
        mids.push(im);
    }
    let top = g
        .derive(
            conjunction(&["m0", "m1", "m2", "m3", "m4", "m5"]),
            "all",
            mids,
        )
        .unwrap();
    let r = run(
        &g,
        &e,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    );
    let d = r.decision(&top).unwrap();
    assert_eq!(d.status, Status::Admitted);
    assert!(d.truncated);
    assert_eq!(d.conditions.len(), kumosql_facts::MAX_ALTERNATIVES);
    assert!(d.conditions.iter().all(|c| c.assumptions.len() == 6));
}

#[test]
fn evidence_labels_are_validated_and_the_table_round_trips() {
    let mut e = EvidenceTable::new();
    let id = nn("a").id();
    assert!(e.attach(id.clone(), Evidence::declared("")).is_err());
    assert!(e
        .attach(id.clone(), Evidence::declared("bad\nlabel"))
        .is_err());
    assert!(e
        .attach(id.clone(), Evidence::declared("x".repeat(500)))
        .is_err());
    e.attach(
        id.clone(),
        Evidence::declared("ok").observed(Observation::passed(id.clone(), t(3))),
    )
    .unwrap();
    let json = serde_json::to_string(&e).unwrap();
    let back: EvidenceTable = serde_json::from_str(&json).unwrap();
    assert_eq!(e, back);
    let bad = json.replace("\"ok\"", "\"\"");
    assert!(serde_json::from_str::<EvidenceTable>(&bad).is_err());
}

#[test]
fn report_round_trips_and_is_deterministic() {
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let a = nn("a");
    let ia = g.assume(a.clone()).unwrap();
    e.attach_to(&a, Evidence::declared("contract")).unwrap();
    g.derive(conjunction(&["a"]), "rule", [ia]).unwrap();
    let ctx = AdmissionContext::new();
    let r1 = run(&g, &e, SelectionPolicy::contractual(), &ctx);
    let r2 = run(&g, &e, SelectionPolicy::contractual(), &ctx);
    assert_eq!(r1, r2);
    let json = serde_json::to_string(&r1).unwrap();
    assert!(!json.contains("password"));
}
