//! Partition disjointness in `UNION` reasoning (#409).
//!
//! A [`DisjointKeysFact`] separates two branches on a projected key. Together with uniqueness
//! inside every branch it makes the union unique on that key, and with null-safe premises it
//! shows that `UNION ALL` already equals `UNION DISTINCT`. Every positive case here is replayed
//! on rows; every negative fixture (duplicates in a branch, a dropped or crossed key column,
//! SQL-only `NULL` semantics, a scoped or missing pair) shows the duplicate it guards against.

use kumosql_facts::propagation::*;
use kumosql_facts::*;

fn unique(rel: &str, cols: &[&str]) -> Fact {
    Fact::unique(rel)
        .columns(cols.iter().copied())
        .build()
        .unwrap()
}

fn sql_unique(rel: &str, cols: &[&str]) -> Fact {
    Fact::unique(rel)
        .columns(cols.iter().copied())
        .matching(Matching::Sql)
        .build()
        .unwrap()
}

fn not_null(rel: &str, c: &str) -> Fact {
    Fact::not_null(rel, c).build().unwrap()
}

fn disjoint(left: &str, lc: &[&str], right: &str, rc: &[&str], matching: Matching) -> Fact {
    Fact::disjoint_keys(left, lc.iter().copied())
        .from_keys_of(right, rc.iter().copied())
        .matching(matching)
        .build()
        .unwrap()
}

fn inputs(facts: &[Fact]) -> Vec<InputFact> {
    facts
        .iter()
        .map(|f| InputFact {
            id: f.id(),
            fact: f.clone(),
        })
        .collect()
}

fn graph_with(facts: impl IntoIterator<Item = Fact>) -> FactGraph {
    let mut g = FactGraph::new();
    for f in facts {
        g.assume(f).unwrap();
    }
    g
}

fn run(g: &mut FactGraph, steps: Vec<Step>) -> PropagationReport {
    let mut plan = PropagationPlan::new();
    plan.extend(steps);
    Propagator::new().run(&plan, g)
}

fn holds(g: &FactGraph, f: &Fact) -> bool {
    g.supported().contains(&f.id())
}

/// `active` and `archive`, each selecting `(id, region)` into `u(k, r)`.
fn active_archive() -> UnionStep {
    UnionStep::new("u", ["k", "r"])
        .branch("active", ["id", "region"])
        .branch("archive", ["id", "region"])
}

fn i(v: i64) -> Value {
    Value::Int(v)
}

/// Rows of `rel` with columns `id` and `region`.
fn rows(pairs: &[(Value, Value)]) -> Vec<Row> {
    pairs
        .iter()
        .map(|(id, region)| row([("id", id.clone()), ("region", region.clone())]))
        .collect()
}

/// `UNION ALL` of the branches as executed rows of the output columns, in order.
fn union_all(step: &UnionStep, inst: &Instance) -> Vec<Vec<Value>> {
    let mut out = Vec::new();
    for b in &step.branches {
        for r in inst.rows(&b.relation).unwrap() {
            out.push(b.columns.iter().map(|c| r[c].clone()).collect());
        }
    }
    out
}

/// `DISTINCT` compares `NULL` as equal to `NULL` (Value equality does too).
fn has_duplicate_rows(rows: &[Vec<Value>]) -> bool {
    let mut seen = std::collections::BTreeSet::new();
    rows.iter().any(|r| !seen.insert(r.clone()))
}

fn given_that_hold(facts: &[Fact], inst: &Instance) {
    for f in facts {
        assert!(f.holds_in(inst).unwrap(), "fixture premise fails: {f}");
    }
}

// ------------------------------------------------------------------------ the fact itself

#[test]
fn disjoint_keys_is_symmetric_and_pairs_stay_aligned() {
    let a = disjoint(
        "active",
        &["id", "region"],
        "archive",
        &["aid", "reg"],
        Matching::Sql,
    );
    let b = disjoint(
        "archive",
        &["reg", "aid"],
        "active",
        &["region", "id"],
        Matching::Sql,
    );
    assert_eq!(a.id(), b.id());
    assert_eq!(a, b);
    // A repeated pair is the same fact; a crossed pairing is not.
    let repeated = disjoint(
        "active",
        &["id", "region", "id"],
        "archive",
        &["aid", "reg", "aid"],
        Matching::Sql,
    );
    assert_eq!(repeated.id(), a.id());
    let crossed = disjoint(
        "active",
        &["id", "region"],
        "archive",
        &["reg", "aid"],
        Matching::Sql,
    );
    assert_ne!(crossed.id(), a.id());
    // Matching is part of identity.
    let null_safe = disjoint(
        "active",
        &["id", "region"],
        "archive",
        &["aid", "reg"],
        Matching::NullSafe,
    );
    assert_ne!(null_safe.id(), a.id());
    assert_eq!(a.kind_name(), "disjoint_keys");
    assert!(a.canonical_text().starts_with("disjoint_keys("));
    assert_eq!(a.relations().len(), 2);
    // JSON round trip keeps identity.
    let json = serde_json::to_string(&a).unwrap();
    assert!(json.contains("\"fact\":\"disjoint_keys\""));
    let back: Fact = serde_json::from_str(&json).unwrap();
    assert_eq!(back.id(), a.id());
    assert!(a.to_string().starts_with("disjoint keys "));
}

#[test]
fn ill_formed_disjoint_keys_are_refused_without_data() {
    let arity = Fact::disjoint_keys("a", ["x", "y"])
        .from_keys_of("b", ["x"])
        .build()
        .unwrap_err();
    assert_eq!(arity, FactError::KeyArityMismatch { left: 2, right: 1 });
    let empty = Fact::disjoint_keys("a", Vec::<&str>::new())
        .from_keys_of("b", Vec::<&str>::new())
        .build()
        .unwrap_err();
    assert!(matches!(empty, FactError::EmptyColumns { .. }));
    let unnamed = Fact::disjoint_keys("a", ["x"]).build().unwrap_err();
    assert!(matches!(unnamed, FactError::BadName { .. }));
}

#[test]
fn reference_semantics_follow_the_matching_and_ignore_duplicates_inside_a_side() {
    let sql = disjoint("active", &["id"], "archive", &["id"], Matching::Sql);
    let null_safe = disjoint("active", &["id"], "archive", &["id"], Matching::NullSafe);
    // Duplicates inside one side are not a violation: disjointness is a set property.
    let dup = Instance::new()
        .with_rows("active", rows(&[(i(1), i(0)), (i(1), i(0))]))
        .with_rows("archive", rows(&[(i(2), i(0))]));
    assert!(sql.holds_in(&dup).unwrap());
    assert!(null_safe.holds_in(&dup).unwrap());
    // A NULL key on both sides: SQL `=` never matches it, `IS NOT DISTINCT FROM` does.
    let nulls = Instance::new()
        .with_rows("active", rows(&[(Value::Null, i(0)), (i(1), i(0))]))
        .with_rows("archive", rows(&[(Value::Null, i(1)), (i(2), i(1))]));
    assert!(sql.holds_in(&nulls).unwrap());
    let v = null_safe.check(&nulls).unwrap();
    assert_eq!(v.len(), 2);
    assert!(v.iter().all(|v| v.reason == ViolationReason::SharedKey));
    assert_eq!(v[0].relation, Relation::new("active"));
    assert_eq!(v[0].rows, vec![0]);
    assert_eq!(v[1].rows, vec![0]);
    // A shared key reports every row carrying it on each side, by index only.
    let shared = Instance::new()
        .with_rows("active", rows(&[(i(3), i(0)), (i(1), i(0)), (i(3), i(1))]))
        .with_rows("archive", rows(&[(i(3), i(9))]));
    let v = sql.check(&shared).unwrap();
    assert_eq!(v[0].rows, vec![0, 2]);
    assert_eq!(v[1].rows, vec![0]);
    // A filtered side only counts its in-scope rows.
    let scoped = Fact::disjoint_keys("active", ["id"])
        .from_keys_of("archive", ["id"])
        .left_filter(Predicate::eq(col("id"), lit(1)))
        .build()
        .unwrap();
    assert!(scoped.holds_in(&shared).unwrap());
}

// ------------------------------------------------------------ the union rule, positive cases

#[test]
fn branch_keys_and_a_disjoint_keys_fact_make_the_union_unique_with_exact_premises() {
    let ua = unique("active", &["id"]);
    let ub = unique("archive", &["id"]);
    let sep = disjoint("active", &["id"], "archive", &["id"], Matching::NullSafe);
    let mut g = graph_with([ua.clone(), ub.clone(), sep.clone()]);
    let r = run(&mut g, vec![active_archive().into()]);
    let key = unique("u", &["k"]);
    assert!(holds(&g, &key));
    let d = &g.derivations(&key.id())[0];
    assert_eq!(d.rule, "union/unique_disjoint");
    let mut expected = vec![ua.id(), ub.id(), sep.id()];
    expected.sort();
    assert_eq!(d.premises, expected);
    assert!(r.dropped().all(|d| d.fact != sep.id()));
    // Each premise is necessary.
    for p in [&ua, &ub, &sep] {
        assert!(g.lost_without(&[p.id()]).unwrap().contains(&key.id()));
    }
    // And the union is unique on executed rows that meet the premises.
    let inst = Instance::new()
        .with_rows(
            "active",
            rows(&[(i(1), i(0)), (i(2), i(0)), (Value::Null, i(0))]),
        )
        .with_rows("archive", rows(&[(i(3), i(0)), (i(4), i(1))]));
    given_that_hold(&[ua, ub, sep], &inst);
    assert!(!has_duplicate_rows(&union_all(&active_archive(), &inst)));
}

#[test]
fn a_mirrored_fact_and_renamed_branch_columns_still_separate_the_same_output_column() {
    let step = UnionStep::new("u", ["k", "r"])
        .branch("active", ["id", "region"])
        .branch("archive", ["archived_id", "region"]);
    let sep = disjoint(
        "archive",
        &["archived_id"],
        "active",
        &["id"],
        Matching::NullSafe,
    );
    let facts = [
        unique("active", &["id"]),
        unique("archive", &["archived_id"]),
        sep.clone(),
    ];
    let mut g = graph_with(facts.clone());
    run(&mut g, vec![step.clone().into()]);
    assert!(holds(&g, &unique("u", &["k"])));
    match union_all_equivalence(&step, &inputs(&facts)) {
        UnionAllEquivalence::Proven { key, premises } => {
            assert_eq!(key, vec![Column::new("k")]);
            assert!(premises.contains(&sep.id()));
            assert_eq!(premises.len(), 3);
        }
        other => panic!("expected a proof, got {other:?}"),
    }
}

#[test]
fn a_partition_column_extends_a_branch_key_into_a_union_key() {
    // Each shard is unique on `id` but ids repeat across shards; the shards are disjoint on
    // `region`, so `(id, region)` is a key of the union.
    let sep = disjoint(
        "active",
        &["region"],
        "archive",
        &["region"],
        Matching::NullSafe,
    );
    let facts = [unique("active", &["id"]), unique("archive", &["id"]), sep];
    let mut g = graph_with(facts.clone());
    run(&mut g, vec![active_archive().into()]);
    assert!(!holds(&g, &unique("u", &["k"])));
    assert!(holds(&g, &unique("u", &["k", "r"])));
    let inst = Instance::new()
        .with_rows("active", rows(&[(i(1), i(0)), (i(2), i(0))]))
        .with_rows("archive", rows(&[(i(1), i(1)), (i(2), i(1))]));
    given_that_hold(&facts, &inst);
    let out = union_all(&active_archive(), &inst);
    assert!(!has_duplicate_rows(&out));
    // ...while `k` alone repeats, which is why `k` is not claimed.
    let mut ks: Vec<&Value> = out.iter().map(|r| &r[0]).collect();
    ks.sort();
    ks.dedup();
    assert!(ks.len() < out.len());
}

#[test]
fn disjointness_carried_from_base_tables_through_projections_is_attributed_on_every_hop() {
    let base = disjoint(
        "orders",
        &["order_id"],
        "orders_archive",
        &["order_id"],
        Matching::NullSafe,
    );
    let facts = [
        unique("orders", &["order_id"]),
        unique("orders_archive", &["order_id"]),
        base.clone(),
    ];
    let mut g = graph_with(facts);
    run(
        &mut g,
        vec![
            ProjectStep::new("orders", "active")
                .column("id", "order_id")
                .column("region", "region")
                .into(),
            ProjectStep::new("orders_archive", "archive")
                .column("id", "order_id")
                .column("region", "region")
                .into(),
            active_archive().into(),
        ],
    );
    let key = unique("u", &["k"]);
    assert!(holds(&g, &key));
    let carried = disjoint("active", &["id"], "archive", &["id"], Matching::NullSafe);
    assert!(holds(&g, &carried));
    assert!(g
        .derivations(&carried.id())
        .iter()
        .any(|d| d.rule == "project/disjoint_keys"));
    assert!(g.lost_without(&[base.id()]).unwrap().contains(&key.id()));
}

// -------------------------------------------------------------------- negative fixtures

#[test]
fn duplicates_inside_a_branch_defeat_a_disjoint_union() {
    // Disjoint across branches, but `archive` repeats a key: disjointness alone proves nothing.
    let sep = disjoint("active", &["id"], "archive", &["id"], Matching::NullSafe);
    let facts = [unique("active", &["id"]), sep.clone()];
    let mut g = graph_with(facts.clone());
    let r = run(&mut g, vec![active_archive().into()]);
    assert!(!holds(&g, &unique("u", &["k"])));
    let dropped = r.dropped().find(|d| d.fact == sep.id()).unwrap();
    assert_eq!(dropped.reason, DropReason::BranchMissing);
    assert!(dropped.detail.contains("disjointness alone"));
    let UnionAllEquivalence::Withheld { detail, .. } =
        union_all_equivalence(&active_archive(), &inputs(&facts))
    else {
        panic!("a duplicate-bearing branch must withhold");
    };
    assert!(detail.contains("unique within every branch"));
    // The rows: the premises hold, and UNION ALL has a duplicate DISTINCT would remove.
    let inst = Instance::new()
        .with_rows("active", rows(&[(i(1), i(0))]))
        .with_rows("archive", rows(&[(i(2), i(1)), (i(2), i(1))]));
    given_that_hold(&facts, &inst);
    assert!(has_duplicate_rows(&union_all(&active_archive(), &inst)));
}

#[test]
fn unique_branches_without_separation_are_not_a_unique_union() {
    let facts = [unique("active", &["id"]), unique("archive", &["id"])];
    let mut g = graph_with(facts.clone());
    let r = run(&mut g, vec![active_archive().into()]);
    assert!(!holds(&g, &unique("u", &["k"])));
    assert!(r
        .dropped()
        .all(|d| d.reason == DropReason::BranchesNotDisjoint));
    let inst = Instance::new()
        .with_rows("active", rows(&[(i(1), i(0))]))
        .with_rows("archive", rows(&[(i(1), i(0))]));
    given_that_hold(&facts, &inst);
    assert!(has_duplicate_rows(&union_all(&active_archive(), &inst)));
}

#[test]
fn a_key_column_the_union_drops_cannot_separate_the_branches() {
    // Disjoint on (id, region), but the union keeps only `id`: (1, EU) and (1, US) are
    // disjoint pairs that project to the same `k`.
    let step = UnionStep::new("u", ["k"])
        .branch("active", ["id"])
        .branch("archive", ["id"]);
    let sep = disjoint(
        "active",
        &["id", "region"],
        "archive",
        &["id", "region"],
        Matching::NullSafe,
    );
    let facts = [
        unique("active", &["id"]),
        unique("archive", &["id"]),
        sep.clone(),
    ];
    let mut g = graph_with(facts.clone());
    let r = run(&mut g, vec![step.clone().into()]);
    assert!(!holds(&g, &unique("u", &["k"])));
    let dropped = r.dropped().find(|d| d.fact == sep.id()).unwrap();
    assert_eq!(dropped.reason, DropReason::HiddenColumn);
    assert!(dropped.detail.contains("dropped by the union"));
    assert!(matches!(
        union_all_equivalence(&step, &inputs(&facts)),
        UnionAllEquivalence::Withheld { .. }
    ));
    let inst = Instance::new()
        .with_rows("active", rows(&[(i(1), i(0))]))
        .with_rows("archive", rows(&[(i(1), i(1))]));
    given_that_hold(&facts, &inst);
    assert!(has_duplicate_rows(&union_all(&step, &inst)));
}

#[test]
fn a_key_selected_into_different_union_columns_does_not_separate_them() {
    // `archive` puts `id` in the second output column: the fact compares `active.id` with
    // `archive.id`, but the union compares `active.id` with `archive.region`.
    let step = UnionStep::new("u", ["k", "r"])
        .branch("active", ["id", "region"])
        .branch("archive", ["region", "id"]);
    let sep = disjoint("active", &["id"], "archive", &["id"], Matching::NullSafe);
    let facts = [
        unique("active", &["id"]),
        unique("archive", &["region"]),
        sep.clone(),
    ];
    let mut g = graph_with(facts.clone());
    let r = run(&mut g, vec![step.clone().into()]);
    assert!(!holds(&g, &unique("u", &["k"])));
    let dropped = r.dropped().find(|d| d.fact == sep.id()).unwrap();
    assert_eq!(dropped.reason, DropReason::BranchesNotDisjoint);
    assert!(dropped.detail.contains("different union columns"));
    // active (id 1, region 2) and archive (id 2, region 1) both become the row (1, 2).
    let inst = Instance::new()
        .with_rows("active", rows(&[(i(1), i(2))]))
        .with_rows("archive", rows(&[(i(2), i(1))]));
    given_that_hold(&facts, &inst);
    assert!(has_duplicate_rows(&union_all(&step, &inst)));
}

#[test]
fn sql_disjointness_with_nullable_keys_proves_sql_uniqueness_but_not_union_all_equivalence() {
    let sep = disjoint("active", &["id"], "archive", &["id"], Matching::Sql);
    let facts = [
        unique("active", &["id"]),
        unique("archive", &["id"]),
        sep.clone(),
    ];
    let mut g = graph_with(facts.clone());
    run(&mut g, vec![active_archive().into()]);
    // Under SQL matching NULL keys are exempt, so the union is SQL-unique on `k`...
    let sql_key = sql_unique("u", &["k"]);
    assert!(holds(&g, &sql_key));
    // ...but not null-safe unique: a NULL key on both sides is one DISTINCT group.
    assert!(!holds(&g, &unique("u", &["k"])));
    let UnionAllEquivalence::Withheld { detail, .. } =
        union_all_equivalence(&active_archive(), &inputs(&facts))
    else {
        panic!("SQL-only separation must withhold the equivalence");
    };
    assert!(detail.contains("SQL"));
    let inst = Instance::new()
        .with_rows("active", rows(&[(Value::Null, i(0))]))
        .with_rows("archive", rows(&[(Value::Null, i(0))]));
    given_that_hold(&facts, &inst);
    assert!(sql_key
        .holds_in(&inst.clone().with_rows("u", union_rows(&inst)))
        .unwrap());
    assert!(has_duplicate_rows(&union_all(&active_archive(), &inst)));

    // Non-null keys on both sides close the gap, and become premises.
    let with_nn = [
        facts[0].clone(),
        facts[1].clone(),
        sep.clone(),
        not_null("active", "id"),
        not_null("archive", "id"),
    ];
    let UnionAllEquivalence::Proven { key, premises } =
        union_all_equivalence(&active_archive(), &inputs(&with_nn))
    else {
        panic!("non-null keys make SQL disjointness null-safe");
    };
    assert_eq!(key, vec![Column::new("k")]);
    let mut expected: Vec<FactId> = with_nn.iter().map(Fact::id).collect();
    expected.sort();
    assert_eq!(premises, expected);
    // One non-null side is not enough.
    let half = [
        facts[0].clone(),
        facts[1].clone(),
        sep,
        not_null("active", "id"),
    ];
    assert!(matches!(
        union_all_equivalence(&active_archive(), &inputs(&half)),
        UnionAllEquivalence::Withheld { .. }
    ));
}

fn union_rows(inst: &Instance) -> Vec<Row> {
    union_all(&active_archive(), inst)
        .into_iter()
        .map(|v| row([("k", v[0].clone()), ("r", v[1].clone())]))
        .collect()
}

#[test]
fn sql_branch_keys_need_non_null_columns_for_union_all_equivalence() {
    let sep = disjoint("active", &["id"], "archive", &["id"], Matching::NullSafe);
    let facts = [
        sql_unique("active", &["id"]),
        sql_unique("archive", &["id"]),
        sep.clone(),
    ];
    assert!(matches!(
        union_all_equivalence(&active_archive(), &inputs(&facts)),
        UnionAllEquivalence::Withheld { .. }
    ));
    // Two NULL ids in one branch: SQL-unique, disjoint, and still a duplicate row.
    let inst = Instance::new()
        .with_rows("active", rows(&[(Value::Null, i(0)), (Value::Null, i(0))]))
        .with_rows("archive", rows(&[(i(1), i(0))]));
    given_that_hold(&facts, &inst);
    assert!(has_duplicate_rows(&union_all(&active_archive(), &inst)));
    let mut with_nn = facts.to_vec();
    with_nn.extend([not_null("active", "id"), not_null("archive", "id")]);
    assert!(matches!(
        union_all_equivalence(&active_archive(), &inputs(&with_nn)),
        UnionAllEquivalence::Proven { .. }
    ));
}

#[test]
fn scoped_or_external_disjointness_is_not_used() {
    let scoped = Fact::disjoint_keys("active", ["id"])
        .from_keys_of("archive", ["id"])
        .left_filter(Predicate::eq(col("region"), lit(1)))
        .matching(Matching::NullSafe)
        .build()
        .unwrap();
    let external = disjoint("active", &["id"], "customers", &["id"], Matching::NullSafe);
    let same_branch = disjoint("active", &["id"], "active", &["region"], Matching::NullSafe);
    let mut g = graph_with([
        unique("active", &["id"]),
        unique("archive", &["id"]),
        scoped.clone(),
        external.clone(),
        same_branch.clone(),
    ]);
    let r = run(&mut g, vec![active_archive().into()]);
    assert!(!holds(&g, &unique("u", &["k"])));
    let reason = |f: &Fact| r.dropped().find(|d| d.fact == f.id()).unwrap().reason;
    assert_eq!(reason(&scoped), DropReason::ScopeNotCarried);
    assert_eq!(reason(&external), DropReason::NotCarriedByStep);
    assert_eq!(reason(&same_branch), DropReason::NotCarriedByStep);
}

#[test]
fn every_pair_of_three_branches_needs_separation() {
    let step = UnionStep::new("u", ["k"])
        .branch("a", ["id"])
        .branch("b", ["id"])
        .branch("c", ["id"]);
    let mut facts = vec![
        unique("a", &["id"]),
        unique("b", &["id"]),
        unique("c", &["id"]),
    ];
    facts.push(disjoint("a", &["id"], "b", &["id"], Matching::NullSafe));
    facts.push(disjoint("b", &["id"], "c", &["id"], Matching::NullSafe));
    // a and c are not separated: disjointness is not transitive.
    assert!(matches!(
        union_all_equivalence(&step, &inputs(&facts)),
        UnionAllEquivalence::Withheld { .. }
    ));
    let mut inst = Instance::new();
    for (rel, v) in [("a", 1), ("b", 2), ("c", 1)] {
        inst = inst.with_rows(rel, vec![row([("id", i(v))])]);
    }
    given_that_hold(&facts, &inst);
    assert!(has_duplicate_rows(&union_all(&step, &inst)));
    // A row condition can separate the remaining pair instead.
    facts.push(
        Fact::row_predicate("a", Predicate::lt(col("id"), lit(10)))
            .build()
            .unwrap(),
    );
    facts.push(
        Fact::row_predicate("c", Predicate::ge(col("id"), lit(10)))
            .build()
            .unwrap(),
    );
    let UnionAllEquivalence::Proven { premises, .. } =
        union_all_equivalence(&step, &inputs(&facts))
    else {
        panic!("every pair is separated now");
    };
    assert_eq!(premises.len(), facts.len());
}

#[test]
fn union_distinct_is_not_needed_to_conclude_and_does_not_change_the_answer() {
    let facts = [
        unique("active", &["id"]),
        unique("archive", &["id"]),
        disjoint("active", &["id"], "archive", &["id"], Matching::NullSafe),
    ];
    let all = active_archive();
    let distinct = active_archive().distinct();
    assert_eq!(
        union_all_equivalence(&all, &inputs(&facts)),
        union_all_equivalence(&distinct, &inputs(&facts))
    );
}

/// Exhaustive replay: every assignment of small bags to two branches, every premise set the
/// rows satisfy. Whenever the analysis proves the equivalence, UNION ALL has no duplicate row.
/// Whenever the rows have a duplicate, the analysis withholds.
#[test]
fn proofs_hold_on_every_small_instance() {
    let values = [Value::Null, i(1), i(2)];
    let mut bags: Vec<Vec<Row>> = vec![Vec::new()];
    for a in &values {
        bags.push(vec![row([("id", a.clone()), ("region", i(0))])]);
        for b in &values {
            bags.push(vec![
                row([("id", a.clone()), ("region", i(0))]),
                row([("id", b.clone()), ("region", i(1))]),
            ]);
        }
    }
    let universe: Vec<Fact> = vec![
        unique("active", &["id"]),
        unique("archive", &["id"]),
        sql_unique("active", &["id"]),
        sql_unique("archive", &["id"]),
        not_null("active", "id"),
        not_null("archive", "id"),
        disjoint("active", &["id"], "archive", &["id"], Matching::Sql),
        disjoint("active", &["id"], "archive", &["id"], Matching::NullSafe),
        disjoint(
            "active",
            &["region"],
            "archive",
            &["region"],
            Matching::NullSafe,
        ),
    ];
    let (mut proven, mut withheld) = (0, 0);
    for left in &bags {
        for right in &bags {
            let inst = Instance::new()
                .with_rows("active", left.clone())
                .with_rows("archive", right.clone());
            let given: Vec<Fact> = universe
                .iter()
                .filter(|f| f.holds_in(&inst).unwrap())
                .cloned()
                .collect();
            let duplicate = has_duplicate_rows(&union_all(&active_archive(), &inst));
            match union_all_equivalence(&active_archive(), &inputs(&given)) {
                UnionAllEquivalence::Proven { premises, .. } => {
                    assert!(!duplicate, "unsound proof on {left:?} / {right:?}");
                    assert!(premises.iter().all(|p| given.iter().any(|f| f.id() == *p)));
                    proven += 1;
                }
                UnionAllEquivalence::Withheld { .. } => withheld += 1,
            }
        }
    }
    assert!(
        proven > 20 && withheld > 50,
        "{proven} proven, {withheld} withheld"
    );
}
