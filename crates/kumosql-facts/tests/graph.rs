//! Derivation graph: alternatives, diamonds, circular support, loss queries, serde.

use kumosql_facts::{Fact, FactGraph, FactId, GraphError};

fn nn(c: &str) -> Fact {
    Fact::not_null("t", c).build().unwrap()
}

/// a -> b, a -> c, (b, c) -> d : a diamond.
fn diamond() -> (FactGraph, [FactId; 4]) {
    let mut g = FactGraph::new();
    let a = g.assume(nn("a")).unwrap();
    let b = g.derive(nn("b"), "rule/ab", [a.clone()]).unwrap();
    let c = g.derive(nn("c"), "rule/ac", [a.clone()]).unwrap();
    let d = g
        .derive(nn("d"), "rule/bcd", [c.clone(), b.clone()])
        .unwrap();
    (g, [a, b, c, d])
}

#[test]
fn diamond_explanation_lists_shared_premise_once_and_is_deterministic() {
    let (g, [a, b, c, d]) = diamond();
    let e = g.explain(&d).unwrap();
    assert_eq!(e.steps.len(), 4, "the shared root appears once");
    assert_eq!(e.steps.last().unwrap().fact, d);
    assert_eq!(e.steps[0].fact, a);
    for s in &e.steps {
        for der in &s.derivations {
            for p in &der.premises {
                let pn = e.steps.iter().find(|x| &x.fact == p).unwrap().number;
                assert!(pn < s.number, "premises come first");
            }
        }
    }
    let last = &e.steps[3].derivations[0];
    assert_eq!(last.premises.len(), 2);
    assert!(last.premises.contains(&b) && last.premises.contains(&c));

    // Same graph built in a different order renders identically.
    let mut g2 = FactGraph::new();
    let a2 = g2.assume(nn("a")).unwrap();
    let c2 = g2.derive(nn("c"), "rule/ac", [a2.clone()]).unwrap();
    let b2 = g2.derive(nn("b"), "rule/ab", [a2]).unwrap();
    let d2 = g2.derive(nn("d"), "rule/bcd", [b2, c2]).unwrap();
    assert_eq!(e.render(), g2.explain(&d2).unwrap().render());
    assert_eq!(e, g2.explain(&d2).unwrap());
    let text = e.render();
    assert!(text.contains("via `rule/bcd` from [2], [3]"), "{text}");
}

#[test]
fn circular_support_is_rejected_and_graph_unchanged() {
    let (mut g, [a, _b, _c, d]) = diamond();
    let before = g.clone();
    // Self support.
    assert!(matches!(
        g.derive(nn("a"), "bad", [a.clone()]),
        Err(GraphError::CircularSupport { .. })
    ));
    // Transitive: a (given!) cannot also follow from d, which depends on a.
    let err = g.derive(nn("a"), "bad", [d.clone()]).unwrap_err();
    match err {
        GraphError::CircularSupport { cycle } => {
            assert_eq!(cycle.first(), cycle.last());
            assert!(cycle.contains(&d));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(g, before);
}

#[test]
fn mutual_support_between_two_new_facts_is_impossible() {
    let mut g = FactGraph::new();
    let x = g.assume(nn("x")).unwrap();
    // y from x, then try x from y: rejected even though x is given.
    let y = g.derive(nn("y"), "r", [x.clone()]).unwrap();
    assert!(g.derive(nn("x"), "r2", [y]).is_err());
    // Unknown premises cannot be used to smuggle in a not-yet-existing cycle.
    let ghost = nn("ghost").id();
    assert_eq!(
        g.derive(nn("z"), "r", [ghost.clone()]).unwrap_err(),
        GraphError::UnknownPremise(ghost)
    );
    assert_eq!(g.len(), 2);
}

#[test]
fn alternative_derivations_keep_a_fact_alive() {
    let mut g = FactGraph::new();
    let p = g.assume(nn("p")).unwrap();
    let q = g.assume(nn("q")).unwrap();
    let goal = g.derive(nn("goal"), "via/p", [p.clone()]).unwrap();
    assert_eq!(g.derive(nn("goal"), "via/q", [q.clone()]).unwrap(), goal);
    assert_eq!(g.derivations(&goal).len(), 2);
    assert!(g
        .lost_without(std::slice::from_ref(&p))
        .unwrap()
        .iter()
        .all(|id| id != &goal));
    assert!(g
        .supported_without(std::slice::from_ref(&p))
        .unwrap()
        .contains(&goal));
    let lost = g.lost_without(&[p.clone(), q.clone()]).unwrap();
    assert!(lost.contains(&goal) && lost.contains(&p) && lost.contains(&q));
    // The explanation after disabling p still shows the lost derivation, marked.
    let e = g.explain_without(&goal, std::slice::from_ref(&p)).unwrap();
    let text = e.render();
    assert!(
        text.contains("(unsupported)") && text.contains("assumption disabled"),
        "{text}"
    );
    assert!(e.steps.last().unwrap().supported);
}

#[test]
fn diamond_needs_both_branches() {
    let (mut g, [a, b, _c, d]) = diamond();
    assert_eq!(g.lost_without(std::slice::from_ref(&a)).unwrap().len(), 4);
    // A second root for c only: disabling a still loses b and d.
    let a2 = g.assume(nn("a2")).unwrap();
    g.derive(nn("c"), "alt", [a2]).unwrap();
    let lost = g.lost_without(&[a]).unwrap();
    assert!(lost.contains(&b) && lost.contains(&d));
}

#[test]
fn a_given_fact_also_derived_survives_disabling() {
    let mut g = FactGraph::new();
    let p = g.assume(nn("p")).unwrap();
    let f = g.assume(nn("f")).unwrap();
    g.derive(nn("f"), "from/p", [p]).unwrap();
    assert!(g.is_given(&f));
    assert!(g
        .supported_without(std::slice::from_ref(&f))
        .unwrap()
        .contains(&f));
    let (g2, [a, ..]) = diamond();
    assert_eq!(g2.supported_without(&[]).unwrap().len(), 4);
    assert!(g2
        .supported_without(std::slice::from_ref(&a))
        .unwrap()
        .is_empty());
}

#[test]
fn disabling_a_non_assumption_is_an_error() {
    let (g, [_a, b, ..]) = diamond();
    assert_eq!(
        g.lost_without(std::slice::from_ref(&b)).unwrap_err(),
        GraphError::NotAssumed(b)
    );
    let unknown = nn("zzz").id();
    assert_eq!(
        g.explain(&unknown).unwrap_err(),
        GraphError::UnknownFact(unknown)
    );
}

#[test]
fn derive_is_idempotent_and_premise_order_irrelevant() {
    let mut g = FactGraph::new();
    let p = g.assume(nn("p")).unwrap();
    let q = g.assume(nn("q")).unwrap();
    g.derive(nn("r"), "rule", [p.clone(), q.clone(), p.clone()])
        .unwrap();
    let id = g.derive(nn("r"), "rule", [q, p]).unwrap();
    assert_eq!(g.derivations(&id).len(), 1);
    assert_eq!(g.assume(nn("p")).unwrap(), g.assume(nn("p")).unwrap());
    assert_eq!(g.len(), 3);
}

#[test]
fn bad_rules_and_facts_are_rejected() {
    let mut g = FactGraph::new();
    assert_eq!(g.derive(nn("x"), "", []).unwrap_err(), GraphError::BadRule);
    assert_eq!(
        g.derive(nn("x"), "a\nb", []).unwrap_err(),
        GraphError::BadRule
    );
    let bad = Fact::Unique(kumosql_facts::UniqueFact {
        scope: kumosql_facts::Scope::all("t"),
        columns: vec![],
        matching: kumosql_facts::Matching::Sql,
    });
    assert!(matches!(g.assume(bad), Err(GraphError::InvalidFact(_))));
    assert!(g.is_empty());
    // A premise-free derivation is allowed (a logical truth) and is supported.
    let id = g.derive(nn("x"), "logic/tautology", []).unwrap();
    assert!(g.supported().contains(&id));
}

#[test]
fn explanation_of_long_chain_does_not_overflow() {
    let mut g = FactGraph::new();
    let mut prev = g.assume(nn("c0")).unwrap();
    for i in 1..5000 {
        prev = g.derive(nn(&format!("c{i}")), "step", [prev]).unwrap();
    }
    assert_eq!(g.explain(&prev).unwrap().steps.len(), 5000);
    assert_eq!(g.supported().len(), 5000);
}

// ---------- serde ----------

fn every_kind() -> Vec<Fact> {
    use kumosql_facts::{col, lit, Matching, Predicate, Scope};
    vec![
        Fact::row_predicate(
            "t",
            Predicate::in_list(col("s"), ["a", "b"]).or(Predicate::is_null(col("s")).negate()),
        )
        .filter(Predicate::ge(col("n"), lit(0)))
        .unknown_permitted()
        .build()
        .unwrap(),
        Fact::unique("t")
            .columns(["a", "b"])
            .matching(Matching::Sql)
            .build()
            .unwrap(),
        Fact::not_null("t", "weird `name`").build().unwrap(),
        Fact::inclusion("c", ["x"])
            .references("p", ["y"])
            .parent_filter(Predicate::eq(col("live"), lit(true)))
            .bag()
            .matching(Matching::NullSafe)
            .build()
            .unwrap(),
        Fact::functional_dependency("t", ["a"], ["b", "c"])
            .build()
            .unwrap(),
        Fact::custom("acme/monotone")
            .scope(Scope::all("events"))
            .parameters(serde_json::json!({"column": "ts", "strict": false}))
            .build()
            .unwrap(),
    ]
}

#[test]
fn every_fact_kind_round_trips_with_the_same_id() {
    for fact in every_kind() {
        let json = serde_json::to_string(&fact).unwrap();
        let back: Fact = serde_json::from_str(&json).unwrap();
        assert_eq!(back, fact, "{json}");
        assert_eq!(back.id(), fact.id());
        let pretty = serde_json::to_string_pretty(&fact).unwrap();
        assert_eq!(serde_json::from_str::<Fact>(&pretty).unwrap(), fact);
    }
}

#[test]
fn graph_round_trips_and_serializes_deterministically() {
    let (mut g, [_, _, _, d]) = diamond();
    for f in every_kind() {
        g.assume(f).unwrap();
    }
    let json = serde_json::to_string(&g).unwrap();
    let back: FactGraph = serde_json::from_str(&json).unwrap();
    assert_eq!(back, g);
    assert_eq!(serde_json::to_string(&back).unwrap(), json);
    assert_eq!(back.explain(&d).unwrap(), g.explain(&d).unwrap());
    assert!(json.contains("\"schema\":\"kumosql/facts/v1\""));
}

#[test]
fn tampered_graphs_are_refused() {
    let (g, [_, b, ..]) = diamond();
    let good: serde_json::Value = serde_json::to_value(&g).unwrap();
    let load = |v: serde_json::Value| serde_json::from_value::<FactGraph>(v);
    assert!(load(good.clone()).is_ok());

    // Wrong schema.
    let mut v = good.clone();
    v["schema"] = "other/v9".into();
    assert!(load(v).unwrap_err().to_string().contains("schema"));

    // Fact id does not match its content.
    let mut v = good.clone();
    v["facts"][0]["id"] = "fact1:00000000000000000000000000000000".into();
    assert!(load(v).unwrap_err().to_string().contains("does not match"));

    // A rule edited without recomputing the derivation id.
    let mut v = good.clone();
    let idx = v["facts"]
        .as_array()
        .unwrap()
        .iter()
        .position(|n| n["id"] == b.as_str())
        .unwrap();
    v["facts"][idx]["derivations"][0]["rule"] = "forged".into();
    assert!(load(v).is_err());

    // A missing premise.
    let mut v = good.clone();
    let facts = v["facts"].as_array_mut().unwrap();
    let a_idx = facts.iter().position(|n| n["given"] == true).unwrap();
    facts.remove(a_idx);
    assert!(load(v).is_err());

    // Duplicate node.
    let mut v = good.clone();
    let first = v["facts"][0].clone();
    v["facts"].as_array_mut().unwrap().push(first);
    assert!(load(v).is_err());
}

#[test]
fn a_forged_cycle_in_serialized_form_is_refused() {
    // Build x <- y legitimately, then splice in y -> x by hand with valid ids.
    let mut g = FactGraph::new();
    let x = g.assume(nn("x")).unwrap();
    let y = g.derive(nn("y"), "r", [x.clone()]).unwrap();
    let mut v = serde_json::to_value(&g).unwrap();
    // Reuse y's derivation shape for x by recomputing nothing: the id check must refuse it,
    // and a hand-built consistent cycle is only possible through the public derive API,
    // which refuses it. Check both barriers.
    let ix = v["facts"]
        .as_array()
        .unwrap()
        .iter()
        .position(|n| n["id"] == x.as_str())
        .unwrap();
    let iy = v["facts"]
        .as_array()
        .unwrap()
        .iter()
        .position(|n| n["id"] == y.as_str())
        .unwrap();
    let dy = v["facts"][iy]["derivations"][0].clone();
    v["facts"][ix]["derivations"] = serde_json::json!([dy]);
    assert!(serde_json::from_value::<FactGraph>(v).is_err());
    assert!(g.derive(nn("x"), "r", [y]).is_err());
}
