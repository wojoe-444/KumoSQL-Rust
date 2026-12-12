//! Replay checks the current plan and graph even if the report was fabricated.
use kumosql_facts::propagation::*;
use kumosql_facts::*;

fn nn(rel: &str, name: &str) -> Fact {
    Fact::not_null(rel, name).build().unwrap()
}

fn strict(
    trace: &PropagationReport,
    plan: &PropagationPlan,
    graph: &FactGraph,
    evidence: &EvidenceTable,
) -> AdmissionReport {
    trace.admit_with_plan(
        plan,
        graph,
        evidence,
        SelectionPolicy::strict(),
        &AdmissionContext::new(),
    )
}

fn enforce(graph: &mut FactGraph, evidence: &mut EvidenceTable, f: Fact) -> FactId {
    let id = graph.assume(f).unwrap();
    evidence
        .attach(id.clone(), Evidence::warehouse_enforced("source"))
        .unwrap();
    id
}

#[test]
fn replay_binds_plan_graph_and_filter_semantics() {
    let plan = PropagationPlan::new()
        .with_step(FilterStep::where_clause(
            "t",
            "f",
            Predicate::gt(col("x"), lit(0)),
        ))
        .with_step(ProjectStep::new("f", "u").column("k", "x"));
    let mut g = FactGraph::new();
    let e = EvidenceTable::new();
    let trace = Propagator::new().run(&plan, &mut g);
    let mut trace: PropagationReport =
        serde_json::from_slice(&serde_json::to_vec(&trace).unwrap()).unwrap();
    let g: FactGraph = serde_json::from_slice(&serde_json::to_vec(&g).unwrap()).unwrap();
    let k = nn("u", "k").id();
    assert!(strict(&trace, &plan, &g, &e).authorizes(&k));
    let mut changed = plan.clone();
    changed.steps[0] = FilterStep::where_clause("t", "f", Predicate::gt(col("x"), lit(1))).into();
    assert!(!strict(&trace, &changed, &g, &e).authorizes(&k));
    let mut altered = FactGraph::new();
    let x = altered
        .derive(nn("f", "x"), "filter/where_not_null", [])
        .unwrap();
    altered
        .derive(nn("u", "k"), "project/not_null", [])
        .unwrap();
    assert!(!strict(&trace, &plan, &altered, &e).authorizes(&k));
    altered
        .derive(nn("u", "k"), "project/not_null", [x])
        .unwrap();
    assert!(strict(&trace, &plan, &altered, &e).authorizes(&k));

    // Even a freshly recomputed digest cannot make a NULL-accepting filter strict.
    changed.steps[0] =
        FilterStep::where_clause("t", "f", Predicate::distinct(col("x"), lit(1))).into();
    trace.plan_fingerprint = Propagator::new()
        .run(&changed, &mut FactGraph::new())
        .plan_fingerprint;
    assert!(!strict(&trace, &changed, &g, &e).authorizes(&k));
    trace.plan_fingerprint = None;
    assert!(!strict(&trace, &plan, &g, &e).authorizes(&k));
}

#[test]
fn matching_forged_graph_and_report_cannot_promote_unrelated_facts() {
    for step in [
        ProjectStep::new("t", "u").column("k", "other"),
        ProjectStep::new("t", "u").opaque_column("k", "cast", ["x"]),
        ProjectStep::new("t", "u")
            .column("k", "x")
            .column("k", "other"),
        ProjectStep::new("t", "u").column("k", "x"),
    ] {
        let plan = PropagationPlan::new().with_step(step.clone());
        for (premise, goal, rule) in [
            (nn("other", "x"), nn("u", "k"), "project/not_null"),
            (nn("t", "x"), nn("v", "k"), "project/not_null"),
            (
                Fact::not_null("t", "x")
                    .filter(Predicate::is_null(col("y")))
                    .build()
                    .unwrap(),
                nn("u", "k"),
                "project/not_null",
            ),
            (nn("t", "x"), nn("u", "k"), "project/unknown"),
            (nn("t", "x"), nn("u", "k"), "project/not_null"),
        ] {
            let mut g = FactGraph::new();
            let mut e = EvidenceTable::new();
            let src = enforce(&mut g, &mut e, premise.clone());
            let mut trace = Propagator::new().run(&plan, &mut FactGraph::new());
            let fact = g.derive(goal.clone(), rule, [src.clone()]).unwrap();
            trace.steps[0].derived.push(DerivationRecord {
                fact: fact.clone(),
                rule: rule.into(),
                premises: vec![src],
            });
            assert!(g.supported().contains(&fact));
            let valid = step == ProjectStep::new("t", "u").column("k", "x")
                && premise == nn("t", "x")
                && goal == nn("u", "k")
                && rule == "project/not_null";
            assert_eq!(strict(&trace, &plan, &g, &e).authorizes(&fact), valid);
        }
    }
}

#[test]
fn failure_blocks_exports_but_independent_support_survives() {
    let plan = PropagationPlan::new()
        .with_step(ProjectStep::new("t", "u").column("k", "x"))
        .with_step(ProjectStep::new("u", "v").column("id", "k"));
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let src = enforce(&mut g, &mut e, nn("t", "x"));
    let trace = Propagator::new().run(&plan, &mut g);
    let mid = nn("u", "k").id();
    let end = nn("v", "id").id();
    let failed =
        |id: FactId| Evidence::asserted("check").observed(Observation::failed(id, Timestamp(1)));
    e.attach(src.clone(), failed(src)).unwrap();
    assert!(!strict(&trace, &plan, &g, &e).authorizes(&end));
    enforce(&mut g, &mut e, nn("u", "k"));
    let report = strict(&trace, &plan, &g, &e);
    assert!(report.authorizes(&end));
    assert!(
        !report
            .explain(&g, &mid)
            .unwrap()
            .steps
            .last()
            .unwrap()
            .derivations[0]
            .admitted
    );
    e.attach(mid.clone(), failed(mid)).unwrap();
    assert!(!strict(&trace, &plan, &g, &e).authorizes(&end));
}

#[test]
fn joint_failure_on_destination_withholds_both_exports() {
    let plan = PropagationPlan::new()
        .with_step(ProjectStep::new("t", "u").column("a", "x").column("b", "y"));
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    for c in ["x", "y"] {
        enforce(&mut g, &mut e, nn("t", c));
    }
    let trace = Propagator::new().run(&plan, &mut g);
    let both = g
        .assume(
            Fact::row_predicate(
                "u",
                Predicate::is_not_null(col("a")).and(Predicate::is_not_null(col("b"))),
            )
            .build()
            .unwrap(),
        )
        .unwrap();
    e.attach(
        both.clone(),
        Evidence::asserted("check").observed(Observation::failed(both, Timestamp(1))),
    )
    .unwrap();
    let mut partial = trace.clone();
    let b = nn("u", "b").id();
    partial.steps[0].derived.retain(|r| r.fact != b);
    let a = nn("u", "a").id();
    assert!(!strict(&partial, &plan, &g, &e).authorizes(&a));
    let mut missing = FactGraph::new();
    for id in g.assumptions() {
        missing.assume(g.fact(id).unwrap().clone()).unwrap();
    }
    missing
        .derive(nn("u", "a"), "project/not_null", [nn("t", "x").id()])
        .unwrap();
    assert!(!strict(&partial, &plan, &missing, &e).authorizes(&a));
    assert!(!strict(&trace, &plan, &missing, &e).authorizes(&a));
    let mut no_failure = e.clone();
    no_failure.disable_label("check");
    let unaffected = strict(&partial, &plan, &g, &no_failure);
    assert!(unaffected.authorizes(&a));
    assert!(!unaffected.authorizes(&b));
    let report = strict(&trace, &plan, &g, &e);
    for c in ["a", "b"] {
        assert_eq!(
            report.decision(&nn("u", c).id()).unwrap().status,
            Status::Withheld
        );
    }
}

#[test]
fn evidence_stays_at_source_and_conflicts_propagate() {
    let plan = PropagationPlan::new().with_step(ProjectStep::new("t", "u").column("k", "x"));
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let src = g.assume(nn("t", "x")).unwrap();
    e.attach(
        src.clone(),
        Evidence::asserted("check").observed(
            Observation::passed(src.clone(), Timestamp(1)).with_population(Population::NonEmpty),
        ),
    )
    .unwrap();
    let trace = Propagator::new().run(&plan, &mut g);
    let end = nn("u", "k").id();
    let ctx = AdmissionContext::new().at(Timestamp(10));
    let policy = SelectionPolicy::strict().with_max_observation_age(2);
    assert!(!trace
        .admit_with_plan(&plan, &g, &e, policy, &ctx)
        .authorizes(&end));
    let r = trace.admit_with_plan(
        &plan,
        &g,
        &e,
        SelectionPolicy::contractual().with_max_observation_age(2),
        &ctx,
    );
    assert_eq!(r.conditions(&end), r.conditions(&src));
    assert!(r.conditions(&end).unwrap()[0].assumptions[0]
        .kinds
        .contains(&AssumptionKind::StaleObservation));
    let analysis = trace.admit_with_plan(
        &plan,
        &g,
        &e,
        SelectionPolicy::default().with_max_observation_age(2),
        &ctx,
    );
    assert_eq!(analysis.conditions(&end), r.conditions(&end));
    assert!(!analysis.authorizes(&end));
    assert!(strict(&trace, &plan, &g, &e).authorizes(&end));
    assert!(e.records(&end).is_empty());
    enforce(
        &mut g,
        &mut e,
        Fact::row_predicate("t", Predicate::is_null(col("x")))
            .build()
            .unwrap(),
    );
    let r = strict(&trace, &plan, &g, &e);
    assert_eq!(r.decision(&end).unwrap().status, Status::Withheld);
    assert!(r
        .decision(&end)
        .unwrap()
        .reasons
        .iter()
        .any(|reason| reason.code == ReasonCode::Withheld && reason.facts.contains(&src)));
}

#[test]
fn unsupported_steps_and_ambiguous_producers_remain_structural() {
    let filter = FilterStep::where_clause("t", "u", Predicate::is_not_null(col("x")));
    for plan in [
        PropagationPlan::new().with_step(filter.clone().incomplete()),
        PropagationPlan::new().with_step(filter.clone().distinct_over(["x"])),
        PropagationPlan::new().with_step(GroupStep::new("t", "u").key(GroupKey::column("x", "x"))),
    ] {
        let mut g = FactGraph::new();
        let mut e = EvidenceTable::new();
        enforce(&mut g, &mut e, nn("t", "x"));
        let trace = Propagator::new().run(&plan, &mut g);
        let goal = nn("u", "x").id();
        assert!(g.supported().contains(&goal));
        assert!(!strict(&trace, &plan, &g, &e).authorizes(&goal));
    }
    let mut g = FactGraph::new();
    let plan = PropagationPlan::new().with_step(filter.clone());
    let mut trace = Propagator::new().run(&plan, &mut g);
    let ambiguous = plan.with_step(filter);
    trace.plan_fingerprint = Propagator::new().run(&ambiguous, &mut g).plan_fingerprint;
    assert!(!strict(&trace, &ambiguous, &g, &EvidenceTable::new()).authorizes(&nn("u", "x").id()));
}

#[test]
fn composite_keys_require_a_bijection_and_the_same_null_semantics() {
    let plan = PropagationPlan::new().with_step(
        ProjectStep::new("t", "u")
            .column("a", "y")
            .column("b", "x")
            .column("c", "x"),
    );
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let src = enforce(
        &mut g,
        &mut e,
        Fact::unique("t")
            .columns(["x", "y"])
            .matching(Matching::Sql)
            .build()
            .unwrap(),
    );
    let mut trace = Propagator::new().run(&plan, &mut g);
    let key = |columns: &[&str], matching| {
        Fact::unique("u")
            .columns(columns.iter().copied())
            .matching(matching)
            .build()
            .unwrap()
    };
    let valid = key(&["a", "b"], Matching::Sql);
    let invalid = [
        key(&["a", "b"], Matching::NullSafe),
        key(&["b", "c"], Matching::Sql),
        key(&["a"], Matching::Sql),
    ];
    for goal in &invalid {
        let fact = g
            .derive(goal.clone(), "project/unique", [src.clone()])
            .unwrap();
        trace.steps[0].derived.push(DerivationRecord {
            fact,
            rule: "project/unique".into(),
            premises: vec![src.clone()],
        });
    }
    let report = strict(&trace, &plan, &g, &e);
    assert!(report.authorizes(&valid.id()));
    for goal in invalid {
        assert!(!report.authorizes(&goal.id()));
    }
}

#[test]
fn derived_only_evidence_can_veto_but_never_support_a_projection() {
    let plan = PropagationPlan::new()
        .with_step(ProjectStep::new("t", "u").column("k", "x").column("a", "y"));
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    enforce(&mut g, &mut e, nn("t", "x"));
    enforce(&mut g, &mut e, nn("t", "y"));
    let trace = Propagator::new().run(&plan, &mut g);
    let k = nn("u", "k").id();
    let a = nn("u", "a").id();
    let missing = g.clone();
    let null = g
        .derive(
            Fact::row_predicate("u", Predicate::is_null(col("k")))
                .build()
                .unwrap(),
            "unsupported",
            [],
        )
        .unwrap();
    e.attach(null.clone(), Evidence::warehouse_enforced("independent"))
        .unwrap();

    for nonempty in [false, true] {
        let mut ctx = AdmissionContext::new();
        if nonempty {
            ctx = ctx.with_nonempty(Scope::all("u"));
        }
        let r = trace.admit_with_plan(&plan, &g, &e, SelectionPolicy::strict(), &ctx);
        assert!(!r.authorizes(&k), "nonempty={nonempty}");
        assert!(r.authorizes(&a));
        assert!(!r.unused_evidence.contains(&null));
        assert_eq!(r.decision(&null).unwrap().status, Status::Excluded);
        let d = r.decision(&k).unwrap();
        if nonempty {
            assert_eq!(d.status, Status::Withheld);
            assert!(!r.consistency.conflicts.is_empty());
        } else {
            assert_eq!(d.status, Status::Admitted);
            assert!(d.conditions.iter().any(|c| c
                .assumptions
                .iter()
                .any(|a| a.kinds.contains(&AssumptionKind::VacuousPopulation))));
        }
    }

    let unresolved = strict(&trace, &plan, &missing, &e);
    assert!(unresolved.decision(&null).is_none());
    assert!(unresolved.admitted().is_empty());
    assert!(unresolved
        .decision(&k)
        .unwrap()
        .reasons
        .iter()
        .any(
            |r| r.code == ReasonCode::UnresolvedEvidence && r.facts == std::slice::from_ref(&null)
        ));
    let ordinary = admit(
        &missing,
        &e,
        SelectionPolicy::strict(),
        &AdmissionContext::new(),
    );
    assert!(ordinary.authorizes(&nn("t", "x").id()));
    assert!(ordinary.unused_evidence.contains(&null));
    e.disable_label("independent");
    e.attach(null, Evidence::declared("unverified")).unwrap();
    for graph in [&g, &missing] {
        assert!(strict(&trace, &plan, graph, &e).authorizes(&k));
    }
}

#[test]
fn veto_only_input_reaches_projection_across_missing_intermediate() {
    let plan = PropagationPlan::new()
        .with_step(ProjectStep::new("t", "f").column("m", "x"))
        .with_step(ProjectStep::new("f", "u").column("k", "m"));
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let x = g.derive(nn("t", "x"), "unsupported", []).unwrap();
    e.attach(x.clone(), Evidence::warehouse_enforced("input"))
        .unwrap();
    let null = enforce(
        &mut g,
        &mut e,
        Fact::row_predicate("u", Predicate::is_null(col("k")))
            .build()
            .unwrap(),
    );
    let trace = Propagator::new().run(&plan, &mut FactGraph::new());
    let r = strict(&trace, &plan, &g, &e);
    assert!(!r.authorizes(&null));
    assert_eq!(r.decision(&null).unwrap().status, Status::Admitted);
    assert_eq!(r.decision(&x).unwrap().status, Status::Excluded);
    assert!(r.decision(&nn("f", "m").id()).is_none());
    assert!(r.decision(&nn("u", "k").id()).is_none());
}

#[test]
fn orphan_failure_cannot_be_hidden_by_omitting_its_node() {
    let plan = PropagationPlan::new().with_step(ProjectStep::new("t", "u").column("k", "x"));
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    enforce(&mut g, &mut e, nn("t", "x"));
    let trace = Propagator::new().run(&plan, &mut g);
    let k = nn("u", "k").id();
    assert!(strict(&trace, &plan, &g, &e).authorizes(&k));
    let omitted = g.clone();
    let id = g
        .assume(
            Fact::row_predicate("u", Predicate::is_not_null(col("k")))
                .build()
                .unwrap(),
        )
        .unwrap();
    e.attach(
        id.clone(),
        Evidence::asserted("check").observed(Observation::failed(id, Timestamp(1))),
    )
    .unwrap();
    assert!(!strict(&trace, &plan, &g, &e).authorizes(&k));
    let unresolved = strict(&trace, &plan, &omitted, &e);
    assert!(!unresolved.authorizes(&k));
    assert!(unresolved
        .decision(&k)
        .unwrap()
        .reasons
        .iter()
        .any(|r| r.code == ReasonCode::UnresolvedEvidence));
    e.disable_label("check");
    assert!(strict(&trace, &plan, &omitted, &e).authorizes(&k));
}

#[test]
fn premise_free_filter_requires_a_snapshot_under_snapshot_policy() {
    let plan = PropagationPlan::new().with_step(FilterStep::where_clause(
        "t",
        "u",
        Predicate::gt(col("x"), lit(0)),
    ));
    let mut g = FactGraph::new();
    let trace = Propagator::new().run(&plan, &mut g);
    let run = |ctx| {
        trace.admit_with_plan(
            &plan,
            &g,
            &EvidenceTable::new(),
            SelectionPolicy::snapshot(),
            &ctx,
        )
    };
    assert!(run(AdmissionContext::new()).admitted().is_empty());
    assert!(run(AdmissionContext::new().on_snapshot(" "))
        .admitted()
        .is_empty());
    assert!(run(AdmissionContext::new().on_snapshot("s")).authorizes(&nn("u", "x").id()));
}

#[test]
fn omitted_filter_guarantee_still_counts_after_projection() {
    let plan = PropagationPlan::new()
        .with_step(FilterStep::where_clause(
            "t",
            "f",
            Predicate::gt(col("y"), lit(0)),
        ))
        .with_step(
            ProjectStep::new("f", "u")
                .column("a", "x")
                .column("b", "y")
                .column("c", "z"),
        );
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let mut partial = Propagator::new().run(&plan, &mut FactGraph::new());
    for step in &mut partial.steps {
        step.derived.clear();
    }
    for (src, dest) in [("x", "a"), ("z", "c")] {
        let mut premise = enforce(&mut g, &mut e, nn("t", src));
        for (step, goal, rule) in [
            (0, nn("f", src), "filter/not_null"),
            (1, nn("u", dest), "project/not_null"),
        ] {
            let fact = g.derive(goal, rule, [premise.clone()]).unwrap();
            partial.steps[step].derived.push(DerivationRecord {
                fact: fact.clone(),
                rule: rule.into(),
                premises: vec![premise],
            });
            premise = fact;
        }
    }
    let a = nn("u", "a").id();
    assert!(strict(&partial, &plan, &g, &e).authorizes(&a));
    let both = g
        .assume(
            Fact::row_predicate(
                "u",
                Predicate::is_not_null(col("a")).and(Predicate::is_not_null(col("b"))),
            )
            .build()
            .unwrap(),
        )
        .unwrap();
    e.attach(
        both.clone(),
        Evidence::asserted("check").observed(Observation::failed(both, Timestamp(1))),
    )
    .unwrap();
    let report = strict(&partial, &plan, &g, &e);
    assert!(!report.authorizes(&a));
    assert!(report.authorizes(&nn("u", "c").id()));
    assert!(report.decision(&nn("u", "b").id()).is_none());
}

fn omitted_where(nonempty: bool) {
    let plan = PropagationPlan::new().with_step(FilterStep::where_clause(
        "t",
        "u",
        Predicate::is_null(col("x")),
    ));
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let source = enforce(&mut g, &mut e, nn("t", "x"));
    let mut missing = g.clone();
    missing
        .derive(nn("u", "x"), "filter/not_null", [source])
        .unwrap();
    let mut trace = Propagator::new().run(&plan, &mut g);
    let goal = nn("u", "x").id();
    let mut ctx = AdmissionContext::new();
    if nonempty {
        ctx = ctx.with_nonempty(Scope::all("u"));
    }
    let check = |trace: &PropagationReport, graph: &FactGraph| {
        let r = trace.admit_with_plan(&plan, graph, &e, SelectionPolicy::strict(), &ctx);
        assert!(!r.authorizes(&goal), "nonempty={nonempty}");
        if nonempty {
            assert!(!r.consistency.conflicts.is_empty());
        } else {
            assert!(r.decision(&goal).unwrap().conditions.iter().any(|c| c
                .assumptions
                .iter()
                .any(|a| a.kinds.contains(&AssumptionKind::VacuousPopulation))));
        }
    };
    check(&trace, &g);
    check(&trace, &missing);
    trace.steps[0].derived.retain(|d| d.rule != "filter/where");
    check(&trace, &g);
    check(&trace, &missing);
}

#[test]
fn omitted_where_preserves_conflict() {
    omitted_where(true);
}

#[test]
fn omitted_where_preserves_vacuity() {
    omitted_where(false);
}

#[test]
fn omitted_projection_cannot_release_an_independent_constraint() {
    let plan = PropagationPlan::new()
        .with_step(FilterStep::where_clause(
            "t",
            "f",
            Predicate::gt(col("x"), lit(0)),
        ))
        .with_step(ProjectStep::new("f", "u").column("k", "x").column("a", "y"));
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let y = enforce(&mut g, &mut e, nn("t", "y"));
    let null = enforce(
        &mut g,
        &mut e,
        Fact::row_predicate("u", Predicate::is_null(col("k")))
            .build()
            .unwrap(),
    );
    let mut missing = g.clone();
    let mid = missing
        .derive(nn("f", "y"), "filter/not_null", [y])
        .unwrap();
    missing
        .derive(nn("u", "a"), "project/not_null", [mid])
        .unwrap();
    let mut trace = Propagator::new().run(&plan, &mut g);
    let k = nn("u", "k").id();
    let check = |trace: &PropagationReport, graph: &FactGraph| {
        let r = strict(trace, &plan, graph, &e);
        assert!(!r.authorizes(&null));
        assert!(r.authorizes(&nn("u", "a").id()));
        assert!(!r.authorizes(&k));
    };
    check(&trace, &g);
    check(&trace, &missing);
    trace.steps[1].derived.retain(|d| d.fact != k);
    check(&trace, &g);
    check(&trace, &missing);
    assert!(strict(&trace, &plan, &missing, &e).decision(&k).is_none());
    assert_eq!(
        strict(&trace, &plan, &g, &e).decision(&k).unwrap().status,
        Status::Excluded
    );
}

#[test]
fn deleting_projection_records_cannot_hide_a_checked_conjunction() {
    let plan = PropagationPlan::new()
        .with_step(ProjectStep::new("t", "u").column("a", "x").column("b", "y"));
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    for c in ["x", "y"] {
        enforce(&mut g, &mut e, nn("t", c));
    }
    let trace = Propagator::new().run(&plan, &mut g);
    let row = |p| Fact::row_predicate("u", p).build().unwrap();
    let either_null = enforce(
        &mut g,
        &mut e,
        row(Predicate::is_null(col("a")).or(Predicate::is_null(col("b")))),
    );
    g.derive(
        row(Predicate::is_not_null(col("a")).and(Predicate::is_not_null(col("b")))),
        "and",
        [nn("u", "a").id(), nn("u", "b").id()],
    )
    .unwrap();
    assert_eq!(trace.steps[0].derived.len(), 2);
    for mask in 0..4 {
        let mut partial = trace.clone();
        partial.steps[0].derived = trace.steps[0]
            .derived
            .iter()
            .enumerate()
            .filter(|(i, _)| mask & (1 << i) != 0)
            .map(|(_, d)| d.clone())
            .collect();
        let r = strict(&partial, &plan, &g, &e);
        assert!(!r.authorizes(&either_null));
        for d in &trace.steps[0].derived {
            assert!(!r.authorizes(&d.fact));
        }
    }
}

#[test]
fn deleting_same_scope_conjunctions_cannot_release_a_projection() {
    let plan = PropagationPlan::new().with_step(ProjectStep::new("t", "u").column("k", "x"));
    let row = |p| Fact::row_predicate("u", p).build().unwrap();
    let null = |c: &str| Predicate::is_null(col(c));
    let present = |c: &str| Predicate::is_not_null(col(c));
    for cols in [
        ["k", "a", "b"],
        ["k", "b", "a"],
        ["a", "k", "b"],
        ["a", "b", "k"],
        ["b", "k", "a"],
        ["b", "a", "k"],
    ] {
        for width in 2..=3 {
            let mut base = FactGraph::new();
            let mut e = EvidenceTable::new();
            enforce(&mut base, &mut e, nn("t", "x"));
            let trace = Propagator::new().run(&plan, &mut base);
            let side = enforce(&mut base, &mut e, nn("u", "side"));
            for c in cols {
                if c != "k" {
                    enforce(&mut base, &mut e, nn("u", c));
                }
            }
            let mut disjunction = null("k").or(null("a"));
            if width == 3 {
                disjunction = disjunction.or(null("b"));
            }
            let either = enforce(&mut base, &mut e, row(disjunction));
            // Every subset of the pair, nested conjunction and report record.
            for mask in 0..8 {
                let mut g = base.clone();
                let mut partial = trace.clone();
                if mask & 4 == 0 {
                    partial.steps[0].derived.clear();
                }
                let mut premises = cols.map(|c| nn("u", c).id()).to_vec();
                if mask & 1 != 0 {
                    let pair = g
                        .derive(
                            row(present(cols[0]).and(present(cols[1]))),
                            "and",
                            premises.drain(..2),
                        )
                        .unwrap();
                    premises.push(pair);
                }
                if mask & 2 != 0 {
                    g.derive(row(Predicate::all(cols.map(present))), "and", premises)
                        .unwrap();
                }
                for nonempty in [true, false] {
                    let mut ctx = AdmissionContext::new();
                    if nonempty {
                        ctx = ctx.with_nonempty(Scope::all("u"));
                    }
                    let r = partial.admit_with_plan(&plan, &g, &e, SelectionPolicy::strict(), &ctx);
                    assert!(r.authorizes(&side));
                    assert_eq!(r.authorizes(&nn("u", "b").id()), width == 2);
                    let k = nn("u", "k").id();
                    for id in [k.clone(), either.clone(), nn("u", "a").id()] {
                        let d = r.decision(&id).unwrap();
                        assert!(
                            !r.authorizes(&id),
                            "{cols:?} {width} {mask} {nonempty} {id}"
                        );
                        if id == k && mask & 4 == 0 {
                            assert_eq!(d.status, Status::Excluded);
                        } else if nonempty {
                            assert_eq!(d.status, Status::Withheld);
                        } else {
                            assert_eq!(d.status, Status::Admitted);
                            assert!(d
                                .conditions
                                .iter()
                                .any(|c| c.assumptions.iter().any(|a| a
                                    .kinds
                                    .contains(&AssumptionKind::VacuousPopulation))));
                        }
                    }
                }
            }
        }
    }
}
