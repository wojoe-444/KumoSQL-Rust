//! Direct contradictions, impossible ranges, vacuous populations and withheld conclusions.

use std::collections::BTreeSet;

use kumosql_facts::{
    admit, check_consistency, col, lit, AdmissionContext, AssumptionKind, ConflictKind, Evidence,
    EvidenceTable, Fact, FactGraph, FactId, Matching, Observation, Population, Predicate,
    ReasonCode, Scope, SelectionPolicy, Status, Timestamp,
};

fn rp(rel: &str, p: Predicate) -> Fact {
    Fact::row_predicate(rel, p).build().unwrap()
}

fn enforced(g: &mut FactGraph, e: &mut EvidenceTable, f: Fact) -> FactId {
    let id = g.assume(f.clone()).unwrap();
    e.attach_to(&f, Evidence::warehouse_enforced("w")).unwrap();
    id
}

fn orders() -> Scope {
    Scope::all("orders")
}

#[test]
fn contradictory_ranges_on_a_nonempty_population_are_a_conflict() {
    let lo = rp("orders", Predicate::gt(col("amount"), lit(10)));
    let hi = rp("orders", Predicate::lt(col("amount"), lit(5)));
    let (a, b) = (lo.id(), hi.id());
    let facts = [(&a, &lo), (&b, &hi)];
    let nonempty = BTreeSet::from([orders()]);
    let report = check_consistency(facts, &nonempty);
    assert_eq!(report.conflicts.len(), 1);
    assert_eq!(
        report.conflicts[0].kind,
        ConflictKind::ContradictoryConstraints
    );
    let mut want = vec![a.clone(), b.clone()];
    want.sort();
    assert_eq!(report.conflicts[0].facts, want);
    assert!(report.vacuities.is_empty());
    // The text names structure, not literal values.
    assert!(!report.conflicts[0].detail.contains("10"));

    // Without knowing the population is nonempty it is only a vacuity.
    let report = check_consistency(facts, &BTreeSet::new());
    assert!(report.conflicts.is_empty());
    assert_eq!(report.vacuities.len(), 1);
}

#[test]
fn one_fact_with_an_impossible_range_is_a_conflict_only_with_rows() {
    let f = rp(
        "orders",
        Predicate::gt(col("amount"), lit(5)).and(Predicate::lt(col("amount"), lit(3))),
    );
    let id = f.id();
    let with_rows = check_consistency([(&id, &f)], &BTreeSet::from([orders()]));
    assert_eq!(
        with_rows.conflicts[0].kind,
        ConflictKind::ImpossibleConstraint
    );
    let without = check_consistency([(&id, &f)], &BTreeSet::new());
    assert!(without.conflicts.is_empty());
    assert_eq!(without.vacuities[0].facts, vec![id]);
}

#[test]
fn not_null_contradicts_a_null_requirement() {
    let nn = Fact::not_null("orders", "shipped_at").build().unwrap();
    let null = rp("orders", Predicate::is_null(col("shipped_at")));
    let (i, j) = (nn.id(), null.id());
    let r = check_consistency([(&i, &nn), (&j, &null)], &BTreeSet::from([orders()]));
    assert_eq!(r.conflicts.len(), 1);
}

#[test]
fn disjoint_scopes_do_not_conflict() {
    let a = Fact::row_predicate("orders", Predicate::gt(col("amount"), lit(10)))
        .filter(Predicate::eq(col("region"), lit("EU")))
        .build()
        .unwrap();
    let b = Fact::row_predicate("orders", Predicate::lt(col("amount"), lit(5)))
        .filter(Predicate::eq(col("region"), lit("US")))
        .build()
        .unwrap();
    let (i, j) = (a.id(), b.id());
    let r = check_consistency([(&i, &a), (&j, &b)], &BTreeSet::from([orders()]));
    assert!(r.conflicts.is_empty() && r.vacuities.is_empty());
}

#[test]
fn overlapping_filtered_scopes_conflict_only_for_a_known_nonempty_overlap() {
    let a = Fact::row_predicate("orders", Predicate::gt(col("amount"), lit(10)))
        .filter(Predicate::eq(col("region"), lit("EU")))
        .build()
        .unwrap();
    let b = Fact::row_predicate("orders", Predicate::lt(col("amount"), lit(5)))
        .filter(Predicate::eq(col("region"), lit("EU")))
        .build()
        .unwrap();
    let (i, j) = (a.id(), b.id());
    let eu = Scope::filtered("orders", Predicate::eq(col("region"), lit("EU")));
    let r = check_consistency([(&i, &a), (&j, &b)], &BTreeSet::from([eu]));
    assert_eq!(r.conflicts.len(), 1);
    // A row count for all orders says nothing about the EU rows.
    let r = check_consistency([(&i, &a), (&j, &b)], &BTreeSet::from([orders()]));
    assert!(r.conflicts.is_empty());
    assert_eq!(r.vacuities.len(), 1);
}

#[test]
fn permitted_unknown_predicates_are_not_judged() {
    // `x > 5` permitting UNKNOWN is satisfied by NULL, so no contradiction can be claimed.
    let a = Fact::row_predicate("orders", Predicate::gt(col("x"), lit(5)))
        .unknown_permitted()
        .build()
        .unwrap();
    let b = Fact::row_predicate("orders", Predicate::lt(col("x"), lit(3)))
        .unknown_permitted()
        .build()
        .unwrap();
    let (i, j) = (a.id(), b.id());
    let r = check_consistency([(&i, &a), (&j, &b)], &BTreeSet::from([orders()]));
    assert!(r.conflicts.is_empty() && r.vacuities.is_empty());
}

#[test]
fn a_vacuous_scope_is_flagged_not_conflicted() {
    let f = Fact::unique("orders")
        .columns(["order_id"])
        .filter(Predicate::False)
        .build()
        .unwrap();
    let id = f.id();
    let r = check_consistency([(&id, &f)], &BTreeSet::from([orders()]));
    assert!(r.conflicts.is_empty());
    assert_eq!(r.vacuities.len(), 1);
    assert!(r.vacuities[0].detail.contains("holds vacuously"));
}

#[test]
fn inclusion_into_an_empty_parent_conflicts_with_nonempty_children() {
    let f = Fact::inclusion("orders", ["customer_id"])
        .references("customers", ["customer_id"])
        .parent_filter(Predicate::False)
        .matching(Matching::NullSafe)
        .build()
        .unwrap();
    let id = f.id();
    let r = check_consistency([(&id, &f)], &BTreeSet::from([orders()]));
    assert_eq!(r.conflicts.len(), 1);
    assert_eq!(r.conflicts[0].kind, ConflictKind::EmptyParent);
    // Under SQL matching all-NULL child tuples need no parent, so it cannot be claimed.
    let sql = Fact::inclusion("orders", ["customer_id"])
        .references("customers", ["customer_id"])
        .parent_filter(Predicate::False)
        .build()
        .unwrap();
    let sid = sql.id();
    let r = check_consistency([(&sid, &sql)], &BTreeSet::from([orders()]));
    assert!(r.conflicts.is_empty());
    // ... unless the child columns are known non-null in the child scope.
    let sql = Fact::inclusion("orders", ["customer_id"])
        .references("customers", ["customer_id"])
        .child_filter(Predicate::is_not_null(col("customer_id")))
        .parent_filter(Predicate::False)
        .build()
        .unwrap();
    let sid = sql.id();
    let child = Scope::filtered("orders", Predicate::is_not_null(col("customer_id")));
    let r = check_consistency([(&sid, &sql)], &BTreeSet::from([child]));
    assert_eq!(r.conflicts[0].kind, ConflictKind::EmptyParent);
}

#[test]
fn conclusions_are_withheld_from_conflicting_premises() {
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let lo = enforced(
        &mut g,
        &mut e,
        rp(
            "orders",
            Predicate::gt(col("amount"), lit(10)).and(Predicate::is_not_null(col("x"))),
        ),
    );
    let hi = enforced(
        &mut g,
        &mut e,
        rp(
            "orders",
            Predicate::lt(col("amount"), lit(5)).and(Predicate::is_not_null(col("y"))),
        ),
    );
    let side = enforced(
        &mut g,
        &mut e,
        Fact::not_null("orders", "order_id").build().unwrap(),
    );
    let from_both = g
        .derive(
            rp(
                "orders",
                Predicate::is_not_null(col("x")).and(Predicate::is_not_null(col("y"))),
            ),
            "uses_both",
            [lo.clone(), hi.clone()],
        )
        .unwrap();
    let from_one = g
        .derive(
            Fact::not_null("orders", "x").build().unwrap(),
            "uses_lo",
            [lo.clone()],
        )
        .unwrap();
    let unrelated = g
        .derive(
            rp("orders", Predicate::is_not_null(col("order_id"))),
            "uses_side",
            [side.clone()],
        )
        .unwrap();

    let ctx = AdmissionContext::new().with_nonempty(orders());
    let r = admit(&g, &e, SelectionPolicy::strict(), &ctx);
    for id in [&lo, &hi, &from_both, &from_one] {
        assert_eq!(r.decision(id).unwrap().status, Status::Withheld, "{id}");
        assert!(!r.authorizes(id));
    }
    assert_eq!(r.decision(&side).unwrap().status, Status::Admitted);
    assert_eq!(r.decision(&unrelated).unwrap().status, Status::Admitted);
    assert_eq!(r.consistency.conflicts.len(), 1);

    let lo_reasons = &r.decision(&lo).unwrap().reasons;
    let conflict = lo_reasons
        .iter()
        .find(|x| x.code == ReasonCode::Conflicting)
        .unwrap();
    assert_eq!(conflict.facts, vec![hi.clone()]);
    let withheld = r
        .decision(&from_both)
        .unwrap()
        .reasons
        .iter()
        .find(|x| x.code == ReasonCode::Withheld)
        .unwrap();
    assert!(withheld.facts.contains(&lo) && withheld.facts.contains(&hi));

    let text = r.explain(&g, &from_both).unwrap().render();
    assert!(text.contains("WITHHELD"), "{text}");
    assert!(text.contains("conflicting"), "{text}");
}

#[test]
fn a_conclusion_with_an_untouched_alternative_is_not_withheld() {
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let lo = enforced(
        &mut g,
        &mut e,
        rp(
            "orders",
            Predicate::gt(col("amount"), lit(10)).and(Predicate::is_not_null(col("order_id"))),
        ),
    );
    enforced(
        &mut g,
        &mut e,
        rp("orders", Predicate::lt(col("amount"), lit(5))),
    );
    let safe = enforced(
        &mut g,
        &mut e,
        Fact::not_null("orders", "order_id").build().unwrap(),
    );
    let goal = rp("orders", Predicate::is_not_null(col("order_id")));
    let id = g.derive(goal.clone(), "tainted", [lo]).unwrap();
    g.derive(goal, "clean", [safe]).unwrap();
    let ctx = AdmissionContext::new().with_nonempty(orders());
    let r = admit(&g, &e, SelectionPolicy::strict(), &ctx);
    assert!(r.authorizes(&id));
}

#[test]
fn a_forged_contradiction_cannot_poison_a_valid_premise() {
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let big = enforced(
        &mut g,
        &mut e,
        rp("orders", Predicate::gt(col("amount"), lit(10))),
    );
    let small = g
        .derive(
            rp("orders", Predicate::lt(col("amount"), lit(5))),
            "bogus_rule",
            [big.clone()],
        )
        .unwrap();
    let ctx = AdmissionContext::new().with_nonempty(orders());
    let r = admit(&g, &e, SelectionPolicy::strict(), &ctx);
    assert_eq!(r.decision(&small).unwrap().status, Status::Excluded);
    assert_eq!(r.decision(&big).unwrap().status, Status::Admitted);
}

#[test]
fn vacuity_is_an_inherited_assumption_not_a_withholding() {
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let impossible = enforced(
        &mut g,
        &mut e,
        rp(
            "orders",
            Predicate::gt(col("amount"), lit(5)).and(Predicate::lt(col("amount"), lit(3))),
        ),
    );
    let derived = g
        .derive(
            rp("orders", Predicate::gt(col("amount"), lit(5))),
            "rule",
            [impossible.clone()],
        )
        .unwrap();
    let r = admit(&g, &e, SelectionPolicy::strict(), &AdmissionContext::new());
    assert!(r.consistency.conflicts.is_empty());
    assert_eq!(r.consistency.vacuities.len(), 1);
    for id in [&impossible, &derived] {
        let d = r.decision(id).unwrap();
        assert_eq!(d.status, Status::Admitted);
        assert!(
            !r.authorizes(id),
            "a vacuous premise is not an unconditional one"
        );
        let kinds: Vec<AssumptionKind> = d.conditions[0]
            .assumptions
            .iter()
            .flat_map(|a| a.kinds.clone())
            .collect();
        assert!(kinds.contains(&AssumptionKind::VacuousPopulation));
    }
    assert!(r
        .decision(&impossible)
        .unwrap()
        .reasons
        .iter()
        .any(|x| x.code == ReasonCode::Vacuous));
}

#[test]
fn an_observed_nonempty_population_turns_a_vacuity_into_a_conflict() {
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let f = rp(
        "orders",
        Predicate::gt(col("amount"), lit(5)).and(Predicate::lt(col("amount"), lit(3))),
    );
    let id = g.assume(f.clone()).unwrap();
    e.attach_to(
        &f,
        Evidence::asserted("check").observed(
            Observation::passed(id.clone(), Timestamp::from_unix_seconds(1))
                .with_population(Population::NonEmpty),
        ),
    )
    .unwrap();
    let r = admit(&g, &e, SelectionPolicy::strict(), &AdmissionContext::new());
    assert_eq!(r.decision(&id).unwrap().status, Status::Withheld);
    assert_eq!(
        r.consistency.conflicts[0].kind,
        ConflictKind::ImpossibleConstraint
    );
}

#[test]
fn joint_budget_withholds_only_the_connected_claims() {
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let safe = enforced(
        &mut g,
        &mut e,
        rp("orders", Predicate::is_null(col("side"))),
    );
    let mut claims = Vec::new();
    for i in 0..9 {
        let p = Predicate::is_null(col("x")).or(Predicate::eq(col("x"), lit(i)));
        claims.push(enforced(&mut g, &mut e, rp("orders", p)));
        if i < 7 {
            continue;
        }
        let r = admit(&g, &e, SelectionPolicy::strict(), &AdmissionContext::new());
        assert!(r.authorizes(&safe));
        assert!(r.consistency.conflicts.is_empty() && r.consistency.vacuities.is_empty());
        for id in &claims {
            assert_eq!(r.authorizes(id), i == 7);
            if i == 8 {
                let d = r.decision(id).unwrap();
                assert_eq!(d.status, Status::Withheld);
                assert!(d
                    .reasons
                    .iter()
                    .any(|r| r.code == ReasonCode::ConsistencyLimit));
            }
        }
    }
}

#[test]
fn permitted_unknown_does_not_close_a_joint_contradiction() {
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let a = enforced(&mut g, &mut e, rp("orders", Predicate::is_null(col("a"))));
    let b = enforced(&mut g, &mut e, rp("orders", Predicate::is_null(col("b"))));
    let p = Predicate::eq(col("a"), lit(1)).or(Predicate::eq(col("b"), lit(2)));
    let weak = enforced(
        &mut g,
        &mut e,
        Fact::row_predicate("orders", p.clone())
            .unknown_permitted()
            .build()
            .unwrap(),
    );
    let ctx = AdmissionContext::new().with_nonempty(orders());
    let r = admit(&g, &e, SelectionPolicy::strict(), &ctx);
    for id in [&a, &b, &weak] {
        assert!(r.authorizes(id));
    }
    let strong = enforced(&mut g, &mut e, rp("orders", p));
    let r = admit(&g, &e, SelectionPolicy::strict(), &ctx);
    for id in [&a, &b, &strong] {
        assert!(!r.authorizes(id));
    }
    assert!(r.authorizes(&weak));
}

#[test]
fn over_budget_filter_only_blocks_its_scope() {
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let filter = Predicate::any((0..257).map(|i| Predicate::eq(col("region"), lit(i))));
    let f = Fact::not_null("orders", "x")
        .filter(filter)
        .build()
        .unwrap();
    let scoped = enforced(&mut g, &mut e, f);
    let safe = enforced(
        &mut g,
        &mut e,
        Fact::not_null("orders", "y").build().unwrap(),
    );
    let r = admit(&g, &e, SelectionPolicy::strict(), &AdmissionContext::new());
    assert!(r.authorizes(&safe));
    assert_eq!(r.decision(&scoped).unwrap().status, Status::Withheld);
}
