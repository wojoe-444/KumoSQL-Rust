use kumosql_facts::*;

fn policies() -> [SelectionPolicy; 4] {
    [
        SelectionPolicy::strict(),
        SelectionPolicy::contractual(),
        SelectionPolicy::snapshot(),
        SelectionPolicy::exploratory(),
    ]
}

fn nn(x: &str) -> Fact {
    Fact::not_null("t", x).build().unwrap()
}
fn both(x: &str, y: &str) -> Fact {
    Fact::row_predicate(
        "t",
        Predicate::is_not_null(col(x)).and(Predicate::is_not_null(col(y))),
    )
    .build()
    .unwrap()
}
fn verified(g: &mut FactGraph, e: &mut EvidenceTable, f: Fact) -> FactId {
    let id = g.assume(f).unwrap();
    e.attach(
        id.clone(),
        Evidence::warehouse_enforced("w").observed(
            Observation::passed(id.clone(), Timestamp(1))
                .on_snapshot("s")
                .with_population(Population::NonEmpty),
        ),
    )
    .unwrap();
    id
}

#[test]
fn provenance_cannot_forge_proofs() {
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let unrelated = verified(&mut g, &mut e, nn("other"));
    let scoped = verified(
        &mut g,
        &mut e,
        Fact::not_null("t", "x")
            .filter(Predicate::is_not_null(col("y")))
            .build()
            .unwrap(),
    );
    let foreign = verified(&mut g, &mut e, Fact::not_null("u", "x").build().unwrap());
    let empty = g.derive(nn("empty"), "invented", []).unwrap();
    let goal = g.derive(nn("x"), "conjunction", [unrelated]).unwrap();
    g.derive(nn("x"), "conjunction", [scoped]).unwrap();
    g.derive(nn("x"), "conjunction", [foreign]).unwrap();
    let forged: FactGraph = serde_json::from_str(&serde_json::to_string(&g).unwrap()).unwrap();
    for graph in [&g, &forged] {
        for policy in policies() {
            let r = admit(graph, &e, policy, &AdmissionContext::new().on_snapshot("s"));
            for id in [&empty, &goal] {
                assert_eq!(r.decision(id).unwrap().status, Status::Excluded);
                assert!(!r.authorizes(id));
                assert!(r
                    .explain(graph, id)
                    .unwrap()
                    .steps
                    .last()
                    .unwrap()
                    .derivations
                    .iter()
                    .all(|d| !d.admitted));
            }
        }
    }
}

#[test]
fn hard_failures_block_all_paths_before_propagation() {
    for given in [false, true] {
        let mut g = FactGraph::new();
        let mut e = EvidenceTable::new();
        let a = verified(&mut g, &mut e, both("x", "a"));
        let b = verified(&mut g, &mut e, both("x", "b"));
        let x = g.derive(nn("x"), "extract", [a.clone()]).unwrap();
        g.derive(nn("x"), "extract", [b]).unwrap();
        if given {
            verified(&mut g, &mut e, nn("x"));
        }
        let y = verified(&mut g, &mut e, nn("y"));
        let downstream = g.derive(both("x", "y"), "combine", [x.clone(), y]).unwrap();
        let independent = g.derive(nn("a"), "extract", [a]).unwrap();
        let clean = verified(&mut g, &mut e, both("a", "c"));
        g.derive(nn("a"), "extract", [clean]).unwrap();
        for snapshot in ["s", "other"] {
            let mut evidence = e.clone();
            evidence
                .attach(
                    x.clone(),
                    Evidence::asserted("failure").observed(
                        Observation::failed(x.clone(), Timestamp(1)).on_snapshot(snapshot),
                    ),
                )
                .unwrap();
            for policy in policies() {
                let r = admit(
                    &g,
                    &evidence,
                    policy,
                    &AdmissionContext::new().on_snapshot("s"),
                );
                let ignored = snapshot == "other" && policy == SelectionPolicy::snapshot();
                for id in [&x, &downstream] {
                    assert_eq!(r.admitted().contains(id), ignored);
                    assert_eq!(r.authorizes(id), ignored);
                }
                assert!(r.admitted().contains(&independent));
                assert!(!r.unused_evidence.contains(&x));
                assert!(r
                    .decision(&x)
                    .unwrap()
                    .reasons
                    .iter()
                    .any(|reason| reason.code
                        == if ignored {
                            ReasonCode::OtherSnapshot
                        } else {
                            ReasonCode::FailedCheck
                        }));
            }
        }
    }
}

#[test]
fn incomplete_or_future_pass_is_never_verification() {
    for obs in [
        Observation::passed(nn("x").id(), Timestamp(1)),
        Observation::passed(nn("x").id(), Timestamp(3)).with_population(Population::NonEmpty),
    ] {
        let mut g = FactGraph::new();
        let mut e = EvidenceTable::new();
        let x = g.assume(nn("x")).unwrap();
        e.attach(
            x.clone(),
            Evidence::asserted("check").observed(obs.on_snapshot("s")),
        )
        .unwrap();
        for policy in policies() {
            let r = admit(
                &g,
                &e,
                policy,
                &AdmissionContext::new().at(Timestamp(2)).on_snapshot("s"),
            );
            assert!(!r.authorizes(&x));
            assert!(!r.decision(&x).unwrap().is_unconditional());
        }
    }
}

#[test]
fn forged_alternative_cannot_discharge_a_contract() {
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let claim = g.assume(both("x", "y")).unwrap();
    e.attach(claim.clone(), Evidence::declared("contract"))
        .unwrap();
    let goal = g.derive(nn("x"), "extract", [claim.clone()]).unwrap();
    g.derive(nn("x"), "extract", []).unwrap();
    let unrelated = verified(&mut g, &mut e, nn("z"));
    g.derive(nn("x"), "extract", [unrelated]).unwrap();
    let graph: FactGraph = serde_json::from_slice(&serde_json::to_vec(&g).unwrap()).unwrap();
    let r = admit(
        &graph,
        &e,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    );
    assert!(!r.authorizes(&goal));
    let paths = r.conditions(&goal).unwrap();
    assert_eq!(paths.len(), 1);
    assert_eq!(paths[0].assumptions[0].fact, claim);
    let reasons = &r.decision(&goal).unwrap().reasons;
    assert_eq!(
        reasons
            .iter()
            .filter(|r| r.code == ReasonCode::UncheckedDerivation)
            .count(),
        2
    );
    assert_eq!(
        reasons
            .iter()
            .filter(|r| r.code == ReasonCode::Derived)
            .count(),
        1
    );
}

#[test]
fn weaker_predicates_cannot_be_strengthened() {
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let p = Predicate::gt(col("x"), lit(0));
    let weak = verified(
        &mut g,
        &mut e,
        Fact::row_predicate("t", p.clone())
            .unknown_permitted()
            .build()
            .unwrap(),
    );
    let strong = g
        .derive(
            Fact::row_predicate("t", p).build().unwrap(),
            "strengthen",
            [weak],
        )
        .unwrap();
    for policy in policies() {
        let r = admit(&g, &e, policy, &AdmissionContext::new().on_snapshot("s"));
        assert!(r.conditions(&strong).is_none());
    }
}

#[test]
fn refutations_follow_checked_implication() {
    for reverse in [false, true] {
        let mut g = FactGraph::new();
        let mut e = EvidenceTable::new();
        let xy = verified(&mut g, &mut e, both("x", "y"));
        let z = verified(&mut g, &mut e, nn("z"));
        let y = g.derive(nn("y"), "extract", [xy.clone()]).unwrap();
        let mut failed = g.derive(nn("x"), "extract", [xy.clone()]).unwrap();
        let mut alias = g
            .derive(
                Fact::row_predicate("t", Predicate::is_not_null(col("x")))
                    .build()
                    .unwrap(),
                "extract",
                [xy.clone()],
            )
            .unwrap();
        if reverse {
            std::mem::swap(&mut failed, &mut alias);
        }
        let child = g
            .derive(both("x", "z"), "combine", [alias.clone(), z.clone()])
            .unwrap();
        e.attach(
            failed.clone(),
            Evidence::asserted("failure")
                .observed(Observation::failed(failed.clone(), Timestamp(1)).on_snapshot("s")),
        )
        .unwrap();
        let restored: (FactGraph, EvidenceTable) =
            serde_json::from_slice(&serde_json::to_vec(&(&g, &e)).unwrap()).unwrap();
        for (graph, evidence) in [(&g, &e), (&restored.0, &restored.1)] {
            for policy in policies() {
                let r = admit(
                    graph,
                    evidence,
                    policy,
                    &AdmissionContext::new().on_snapshot("s"),
                );
                for id in [&alias, &failed, &child, &xy, &y] {
                    assert_eq!(
                        r.decision(id).unwrap().status,
                        Status::Excluded,
                        "{policy:?} {id:?}"
                    );
                    assert!(!r.authorizes(id));
                }
                for id in [&alias, &xy, &child] {
                    assert!(r
                        .decision(id)
                        .unwrap()
                        .reasons
                        .iter()
                        .any(|reason| reason.code == ReasonCode::FailedCheck
                            && reason.facts == [failed.clone()]));
                }
                assert!(r.admitted().contains(&z));
            }
        }
    }
}

#[test]
fn refutations_respect_scope_and_unknown_handling() {
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let failed = g.assume(nn("x")).unwrap();
    e.attach(
        failed.clone(),
        Evidence::asserted("check").observed(Observation::failed(failed, Timestamp(1))),
    )
    .unwrap();
    let p = Predicate::is_not_null(col("x"));
    let independent = [
        Fact::row_predicate("u", p.clone()).build().unwrap(),
        Fact::row_predicate("t", p.clone())
            .filter(Predicate::is_not_null(col("y")))
            .build()
            .unwrap(),
        Fact::row_predicate("t", p)
            .unknown_permitted()
            .build()
            .unwrap(),
    ]
    .map(|fact| verified(&mut g, &mut e, fact));
    for policy in policies() {
        let r = admit(&g, &e, policy, &AdmissionContext::new().on_snapshot("s"));
        assert_eq!(r.admitted(), independent.iter().cloned().collect());
    }
}

#[test]
fn pinned_proofs_require_snapshot_verification_even_for_enforced_claims() {
    for snapshot in [None, Some("current"), Some("historical")] {
        let mut g = FactGraph::new();
        let mut e = EvidenceTable::new();
        let xy = g.assume(both("x", "y")).unwrap();
        let x = g.derive(nn("x"), "extract", [xy.clone()]).unwrap();
        let mut record = Evidence::warehouse_enforced("current");
        if let Some(s) = snapshot {
            record = record.observed(
                Observation::passed(xy.clone(), Timestamp(1))
                    .with_population(Population::NonEmpty)
                    .on_snapshot(s),
            );
        }
        e.attach(xy.clone(), record).unwrap();
        for policy in policies() {
            let r = admit(
                &g,
                &e,
                policy,
                &AdmissionContext::new().on_snapshot("historical"),
            );
            let verified = snapshot == Some("historical");
            assert!(r
                .decision(&xy)
                .unwrap()
                .reasons
                .iter()
                .any(|reason| reason.code == ReasonCode::EnforcementIgnored));
            for id in [&xy, &x] {
                assert_eq!(
                    r.authorizes(id),
                    verified && policy != SelectionPolicy::exploratory()
                );
                assert_eq!(
                    r.admitted().contains(id),
                    verified
                        || policy == SelectionPolicy::contractual()
                        || policy == SelectionPolicy::exploratory()
                );
                if !verified {
                    assert!(!r.decision(id).unwrap().is_unconditional());
                }
            }
        }
    }
}

#[test]
fn observation_age_can_exceed_i64_max() {
    for observed in [-1, 0] {
        let mut g = FactGraph::new();
        let mut e = EvidenceTable::new();
        let x = g.assume(nn("x")).unwrap();
        e.attach(
            x.clone(),
            Evidence::asserted("check").observed(
                Observation::passed(x.clone(), Timestamp(observed))
                    .with_population(Population::NonEmpty),
            ),
        )
        .unwrap();
        let r = admit(
            &g,
            &e,
            SelectionPolicy::strict().with_max_observation_age(i64::MAX),
            &AdmissionContext::new().at(Timestamp(i64::MAX)),
        );
        assert_eq!(r.authorizes(&x), observed == 0);
    }
}
