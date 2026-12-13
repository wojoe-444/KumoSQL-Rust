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

fn check_failure(candidate: Fact, failure: Fact, blocked: bool) {
    let mut graph = FactGraph::new();
    let mut evidence = EvidenceTable::new();
    let source = verified(&mut graph, &mut evidence, candidate);
    let failed = graph.assume(failure).unwrap();
    assert_ne!(source, failed);
    evidence
        .attach(
            failed.clone(),
            Evidence::asserted("check")
                .observed(Observation::failed(failed.clone(), Timestamp(2)).on_snapshot("s")),
        )
        .unwrap();
    for policy in policies() {
        let report = admit(
            &graph,
            &evidence,
            policy,
            &AdmissionContext::new().on_snapshot("s"),
        );
        assert_eq!(
            report.decision(&source).unwrap().status == Status::Excluded,
            blocked
        );
        assert_eq!(
            report
                .decision(&source)
                .unwrap()
                .reasons
                .iter()
                .any(|reason| reason.code == ReasonCode::FailedCheck
                    && reason.facts == [failed.clone()]),
            blocked
        );
    }
}

#[test]
fn scoped_sql_failure_refutes_global_null_safe_subset_key() {
    let failed = Fact::unique("`p.d.T`")
        .columns(["a", "b"])
        .matching(Matching::Sql)
        .filter(Predicate::is_not_null(col("flag")))
        .build()
        .unwrap();
    let key = Fact::unique("p.d.T").columns(["A"]).build().unwrap();
    check_failure(key.clone(), failed.clone(), true);
    check_failure(failed.clone(), key, false);
    check_failure(
        Fact::unique("p.d.t").columns(["A"]).build().unwrap(),
        failed,
        false,
    );
    check_failure(
        Fact::unique("t")
            .columns(["a"])
            .matching(Matching::Sql)
            .build()
            .unwrap(),
        Fact::unique("t").columns(["a", "b"]).build().unwrap(),
        false,
    );
}

#[test]
fn dependency_failure_refutes_stronger_dependencies_and_keys() {
    let failed = Fact::functional_dependency("t", ["a", "b"], ["c"])
        .determinant_matching(Matching::Sql)
        .filter(Predicate::is_not_null(col("flag")))
        .build()
        .unwrap();
    check_failure(
        Fact::functional_dependency("`t`", ["A"], ["C", "d"])
            .build()
            .unwrap(),
        failed.clone(),
        true,
    );
    check_failure(
        Fact::unique("t").columns(["B"]).build().unwrap(),
        failed.clone(),
        true,
    );
    check_failure(
        Fact::functional_dependency("t", ["a"], ["d"])
            .build()
            .unwrap(),
        failed,
        false,
    );
}

#[test]
fn inclusion_failure_respects_scope_direction_pairing_and_sql_exemptions() {
    let filter = Predicate::is_not_null(col("flag"));
    let failed = Fact::inclusion("t", ["a"])
        .references("p", ["x"])
        .child_filter(filter.clone())
        .build()
        .unwrap();
    let composite = |matching| {
        Fact::inclusion("`t`", ["B", "A"])
            .references("`p`", ["Y", "X"])
            .matching(matching)
            .bag()
            .parent_filter(filter.clone())
            .build()
            .unwrap()
    };
    check_failure(composite(Matching::NullSafe), failed.clone(), true);
    check_failure(composite(Matching::Sql), failed.clone(), false);
    check_failure(
        Fact::inclusion("t", ["a", "b"])
            .references("p", ["y", "x"])
            .matching(Matching::NullSafe)
            .build()
            .unwrap(),
        failed,
        false,
    );
    check_failure(
        Fact::inclusion("t", ["a"])
            .references("p", ["x"])
            .build()
            .unwrap(),
        Fact::inclusion("t", ["a"])
            .references("p", ["x"])
            .parent_filter(filter)
            .build()
            .unwrap(),
        false,
    );
}

#[test]
fn row_failure_matches_column_aliases_without_folding_table_case() {
    let failed = Fact::row_predicate("`t`", Predicate::is_not_null(col("`A`")))
        .filter(Predicate::is_not_null(col("Flag")))
        .build()
        .unwrap();
    check_failure(
        Fact::not_null("t", "a")
            .filter(Predicate::is_not_null(col("flag")))
            .build()
            .unwrap(),
        failed.clone(),
        true,
    );
    check_failure(Fact::not_null("T", "a").build().unwrap(), failed, false);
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
    let equivalent = verified(&mut g, &mut e, row_claim(p.clone(), true));
    let independent = [
        Fact::row_predicate("u", p.clone()).build().unwrap(),
        Fact::row_predicate("t", p.clone())
            .filter(Predicate::is_not_null(col("y")))
            .build()
            .unwrap(),
        Fact::row_predicate("t", Predicate::gt(col("x"), lit(0)))
            .unknown_permitted()
            .build()
            .unwrap(),
    ]
    .map(|fact| verified(&mut g, &mut e, fact));
    for policy in policies() {
        let r = admit(&g, &e, policy, &AdmissionContext::new().on_snapshot("s"));
        assert!(!r.admitted().contains(&equivalent));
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

#[test]
fn joint_failure_blocks_separate_exports_and_combined_proof() {
    for weak in [true, false] {
        let mut g = FactGraph::new();
        let mut e = EvidenceTable::new();
        let x = g.assume(nn("x")).unwrap();
        e.attach(
            x.clone(),
            Evidence::asserted("pass").observed(
                Observation::passed(x.clone(), Timestamp(1)).with_population(Population::NonEmpty),
            ),
        )
        .unwrap();
        let yz = g.assume(both("y", "z")).unwrap();
        e.attach(yz.clone(), Evidence::warehouse_enforced("w"))
            .unwrap();
        let xy = g
            .assume(row_claim(
                Predicate::is_not_null(col("x")).and(Predicate::is_not_null(col("y"))),
                weak,
            ))
            .unwrap();
        e.attach(
            xy.clone(),
            Evidence::asserted("check").observed(Observation::failed(xy.clone(), Timestamp(2))),
        )
        .unwrap();
        let xz = g
            .derive(both("x", "z"), "combine", [x.clone(), yz.clone()])
            .unwrap();
        let z = g.derive(nn("z"), "extract", [yz.clone()]).unwrap();
        g.derive(both("x", "z"), "via z", [x.clone(), z]).unwrap();
        for policy in [SelectionPolicy::contractual(), SelectionPolicy::strict()] {
            let r = admit(
                &g,
                &e,
                policy.with_max_observation_age(10),
                &AdmissionContext::new().at(Timestamp(2)),
            );
            // (NULL, 1, 1) satisfies enforcement and witnesses both failures.
            assert!(!r.authorizes(&xz), "{policy:?}");
            for id in [&x, &yz, &xz] {
                assert_eq!(r.decision(id).unwrap().status, Status::Withheld);
                assert!(!r.admitted().contains(id));
            }
        }
    }
}

#[test]
fn joint_failure_survives_extraction_but_spares_independent_paths() {
    for weak in [true, false] {
        for independent in [false, true] {
            let mut g = FactGraph::new();
            let mut e = EvidenceTable::new();
            let x = verified(&mut g, &mut e, nn("x"));
            let yz = verified(&mut g, &mut e, both("y", "z"));
            let other = verified(&mut g, &mut e, Fact::not_null("u", "y").build().unwrap());
            let zw = verified(&mut g, &mut e, both("z", "w"));
            let xy = g
                .assume(row_claim(
                    Predicate::is_not_null(col("x")).and(Predicate::is_not_null(col("y"))),
                    weak,
                ))
                .unwrap();
            let z = g.derive(nn("z"), "extract", [yz.clone()]).unwrap();
            if independent {
                g.derive(nn("z"), "independent", [zw.clone()]).unwrap();
            }
            let xz = g
                .derive(both("x", "z"), "combine", [x.clone(), z.clone()])
                .unwrap();
            let nested = g
                .derive(
                    Fact::row_predicate("t", Predicate::is_not_null(col("z")))
                        .build()
                        .unwrap(),
                    "extract again",
                    [xz.clone()],
                )
                .unwrap();
            for snapshot in ["s", "other"] {
                let mut evidence = e.clone();
                evidence
                    .attach(
                        xy.clone(),
                        Evidence::asserted("check").observed(
                            Observation::failed(xy.clone(), Timestamp(2)).on_snapshot(snapshot),
                        ),
                    )
                    .unwrap();
                for policy in policies() {
                    let r = admit(
                        &g,
                        &evidence,
                        policy,
                        &AdmissionContext::new().on_snapshot("s").at(Timestamp(2)),
                    );
                    let applies = snapshot == "s" || policy.kind != PolicyKind::Snapshot;
                    for id in [&x, &yz, &xz, &nested] {
                        assert_eq!(r.admitted().contains(id), !applies);
                    }
                    if applies {
                        assert!(r
                            .decision(&yz)
                            .unwrap()
                            .reasons
                            .iter()
                            .any(|reason| reason.code == ReasonCode::Conflicting
                                && reason.facts == [xy.clone()]));
                    }
                    assert!(r.admitted().contains(&zw));
                    assert!(r.admitted().contains(&other));
                    assert_eq!(r.admitted().contains(&z), independent || !applies);
                    let explanation = r.explain(&g, &z).unwrap();
                    for edge in &explanation.steps.last().unwrap().derivations {
                        assert_eq!(edge.admitted, edge.rule == "independent" || !applies);
                    }
                }
            }
        }
    }
}

#[test]
fn incomplete_coverage_never_crosses_scopes_or_uses_excluded_sources() {
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let x = verified(&mut g, &mut e, nn("x"));
    let y = verified(
        &mut g,
        &mut e,
        Fact::not_null("t", "y")
            .filter(Predicate::is_not_null(col("z")))
            .build()
            .unwrap(),
    );
    let xy = g.assume(both("x", "y")).unwrap();
    e.attach(
        xy.clone(),
        Evidence::asserted("check")
            .observed(Observation::failed(xy, Timestamp(2)).on_snapshot("s")),
    )
    .unwrap();
    for policy in policies() {
        let r = admit(&g, &e, policy, &AdmissionContext::new().on_snapshot("s"));
        assert_eq!(
            r.admitted(),
            std::collections::BTreeSet::from([x.clone(), y.clone()])
        );
    }
}

fn row_claim(p: Predicate, weak: bool) -> Fact {
    let builder = Fact::row_predicate("t", p);
    if weak {
        builder.unknown_permitted()
    } else {
        builder
    }
    .build()
    .unwrap()
}

#[test]
fn failure_coverage_tracks_allowed_truths_per_atom() {
    let x = Predicate::is_not_null(col("x"));
    let y = Predicate::gt(col("y"), lit(0));
    for (atom, nullable) in [
        (x.clone(), false),
        (Predicate::is_null(col("x")), false),
        (Predicate::compare(CmpOp::Distinct, col("x"), lit(1)), false),
        (
            Predicate::compare(CmpOp::NotDistinct, col("x"), lit(1)),
            false,
        ),
        (Predicate::in_list(col("y"), [1, 2]), true),
        (y.clone(), true),
        (x.clone().or(y.clone()), true),
        (x.clone().and(y.clone()), true),
    ] {
        for (source_weak, failed_weak) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let mut g = FactGraph::new();
            let mut e = EvidenceTable::new();
            let source = verified(
                &mut g,
                &mut e,
                row_claim(
                    atom.clone().and(Predicate::is_not_null(col("z"))),
                    source_weak,
                ),
            );
            let failed = g.assume(row_claim(atom.clone(), failed_weak)).unwrap();
            e.attach(
                failed.clone(),
                Evidence::asserted("check")
                    .observed(Observation::failed(failed.clone(), Timestamp(2))),
            )
            .unwrap();
            let r = admit(&g, &e, SelectionPolicy::strict(), &AdmissionContext::new());
            let survives = nullable && source_weak && !failed_weak;
            assert_eq!(
                r.authorizes(&source),
                survives,
                "{atom:?} {source_weak} {failed_weak}"
            );
            if !survives {
                assert!(r
                    .decision(&source)
                    .unwrap()
                    .reasons
                    .iter()
                    .any(|reason| reason.code == ReasonCode::FailedCheck
                        && reason.facts == [failed.clone()]));
            }
        }
    }
}

#[test]
fn joint_mixed_conjunction_needs_sufficient_support_for_each_term() {
    for (x_weak, y_weak) in [(false, false), (true, false), (false, true), (true, true)] {
        for failed_weak in [false, true] {
            let mut g = FactGraph::new();
            let mut e = EvidenceTable::new();
            let x = Predicate::is_not_null(col("x"));
            let y = Predicate::gt(col("y"), lit(0));
            let a = verified(
                &mut g,
                &mut e,
                row_claim(x.clone().and(Predicate::gt(col("extra"), lit(0))), x_weak),
            );
            let b = verified(&mut g, &mut e, row_claim(y.clone(), y_weak));
            let failed = g.assume(row_claim(x.and(y), failed_weak)).unwrap();
            e.attach(
                failed.clone(),
                Evidence::asserted("check").observed(Observation::failed(failed, Timestamp(2))),
            )
            .unwrap();
            let r = admit(&g, &e, SelectionPolicy::strict(), &AdmissionContext::new());
            for id in [&a, &b] {
                assert_eq!(
                    r.authorizes(id),
                    y_weak && !failed_weak,
                    "{x_weak} {y_weak} {failed_weak}"
                );
            }
        }
    }
}

#[test]
fn failed_disjointness_refutes_every_stronger_disjointness_claim() {
    let disjoint = |l: &str, lc: &[&str], r: &str, rc: &[&str], m: Matching| {
        Fact::disjoint_keys(l, lc.iter().copied())
            .from_keys_of(r, rc.iter().copied())
            .matching(m)
    };
    // Failed: SQL disjointness of active archive rows on (id, region).
    let failed = || {
        disjoint(
            "active",
            &["id", "region"],
            "archive",
            &["id", "region"],
            Matching::Sql,
        )
        .right_filter(Predicate::eq(col("archived"), lit(true)))
        .build()
        .unwrap()
    };
    // Stronger: every archive row, fewer key columns, null-safe, written the other way round.
    let stronger = disjoint("archive", &["id"], "active", &["id"], Matching::NullSafe)
        .build()
        .unwrap();
    check_failure(stronger, failed(), true);
    // Not stronger: more key columns (agreement on more columns is rarer).
    let wider = disjoint(
        "active",
        &["id", "region", "day"],
        "archive",
        &["id", "region", "day"],
        Matching::Sql,
    )
    .build()
    .unwrap();
    check_failure(wider, failed(), false);
    // Not stronger: a narrower side.
    let narrower = disjoint("active", &["id"], "archive", &["id"], Matching::Sql)
        .right_filter(Predicate::eq(col("archived"), lit(true)))
        .left_filter(Predicate::eq(col("region"), lit(1)))
        .build()
        .unwrap();
    check_failure(narrower, failed(), false);
    // Not stronger: crossed columns.
    let crossed = disjoint(
        "active",
        &["id"],
        "archive",
        &["region"],
        Matching::NullSafe,
    )
    .build()
    .unwrap();
    check_failure(crossed, failed(), false);
    // SQL disjointness does not imply a failed null-safe claim.
    let null_safe_failed = disjoint("active", &["id"], "archive", &["id"], Matching::NullSafe)
        .build()
        .unwrap();
    let sql = disjoint("active", &["id"], "archive", &["id"], Matching::Sql)
        .build()
        .unwrap();
    check_failure(sql, null_safe_failed, false);
}
