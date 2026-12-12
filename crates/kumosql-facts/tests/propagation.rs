//! Behavior of fact propagation across projections, filters, grouping and unions.
//!
//! Soundness against the reference evaluator lives in `propagation_soundness.rs`.

use kumosql_facts::propagation::*;
use kumosql_facts::*;

fn unique(rel: &str, cols: &[&str]) -> Fact {
    Fact::unique(rel)
        .columns(cols.iter().copied())
        .build()
        .unwrap()
}

fn not_null(rel: &str, c: &str) -> Fact {
    Fact::not_null(rel, c).build().unwrap()
}

fn graph_with(facts: impl IntoIterator<Item = Fact>) -> FactGraph {
    let mut g = FactGraph::new();
    for f in facts {
        g.assume(f).unwrap();
    }
    g
}

fn holds(g: &FactGraph, f: &Fact) -> bool {
    g.supported().contains(&f.id())
}

fn run(g: &mut FactGraph, steps: Vec<Step>) -> PropagationReport {
    let mut plan = PropagationPlan::new();
    plan.extend(steps);
    Propagator::new().run(&plan, g)
}

fn reasons(report: &PropagationReport) -> Vec<DropReason> {
    report.dropped().map(|d| d.reason).collect()
}

// ------------------------------------------------------------------ projections and renames

#[test]
fn multi_hop_aliases_carry_a_key_and_record_every_hop() {
    let key = unique("raw", &["id"]);
    let mut g = graph_with([key.clone(), not_null("raw", "id")]);
    let report = run(
        &mut g,
        vec![
            ProjectStep::new("raw", "stg")
                .column("order_id", "id")
                .into(),
            ProjectStep::new("stg", "int")
                .column("oid", "order_id")
                .column("order_id2", "order_id")
                .into(),
            ProjectStep::new("int", "mart").column("k", "oid").into(),
        ],
    );
    // Only the unused alias `order_id2` stops, at the last hop, and it says so.
    let dropped: Vec<_> = report.dropped().collect();
    assert_eq!(dropped.len(), 2);
    assert!(dropped
        .iter()
        .all(|d| d.reason == DropReason::HiddenColumn && d.detail.contains("order_id2")));
    let end = unique("mart", &["k"]);
    assert!(holds(&g, &end));
    assert!(holds(&g, &not_null("mart", "k")));
    // The explanation walks all four relations with the exact premises, premises first.
    let explanation = g.explain(&end.id()).unwrap();
    assert_eq!(explanation.steps.len(), 4);
    let last = explanation.steps.last().unwrap();
    assert_eq!(last.derivations.len(), 1);
    assert_eq!(last.derivations[0].rule, "project/unique");
    assert_eq!(
        last.derivations[0].premises,
        vec![unique("int", &["oid"]).id()]
    );
}

#[test]
fn an_alias_of_the_same_column_gets_its_own_copy() {
    let mut g = graph_with([unique("t", &["a"])]);
    run(
        &mut g,
        vec![ProjectStep::new("t", "u")
            .column("x", "a")
            .column("y", "a")
            .into()],
    );
    assert!(holds(&g, &unique("u", &["x"])));
    assert!(holds(&g, &unique("u", &["y"])));
}

#[test]
fn a_hidden_determinant_stops_a_dependency_and_a_composite_key() {
    let fd = Fact::functional_dependency("t", ["a", "b"], ["c"])
        .build()
        .unwrap();
    let key = unique("t", &["a", "b"]);
    let mut g = graph_with([fd.clone(), key.clone()]);
    let report = run(
        &mut g,
        vec![ProjectStep::new("t", "u")
            .column("a", "a")
            .column("c", "c")
            .into()],
    );
    assert!(!g.ids().any(|id| g
        .fact(id)
        .is_some_and(|f| f.relations().iter().any(|r| r.as_str() == "u"))));
    let dropped: Vec<_> = report.dropped().collect();
    assert_eq!(dropped.len(), 2);
    assert!(dropped.iter().all(|d| d.reason == DropReason::HiddenColumn));
    assert!(dropped.iter().any(|d| d.detail.contains("`b`")));
    // The dropped fact's own premise path is available.
    let path = dropped[0].path(&g).unwrap();
    assert_eq!(path.target, dropped[0].fact);
}

#[test]
fn a_dependency_keeps_the_dependents_that_survive() {
    let fd = Fact::functional_dependency("t", ["a"], ["b", "c"])
        .build()
        .unwrap();
    let mut g = graph_with([fd]);
    run(
        &mut g,
        vec![ProjectStep::new("t", "u")
            .column("a", "a")
            .column("c", "c")
            .into()],
    );
    let expect = Fact::functional_dependency("u", ["a"], ["c"])
        .build()
        .unwrap();
    assert!(holds(&g, &expect));
}

#[test]
fn an_opaque_expression_carries_nothing_and_says_why() {
    let mut g = graph_with([unique("t", &["id"]), not_null("t", "id")]);
    let report = run(
        &mut g,
        vec![ProjectStep::new("t", "u")
            .opaque_column("id", "CAST", ["id"])
            .into()],
    );
    assert_eq!(reasons(&report), vec![DropReason::OpaqueExpression; 2]);
    assert!(report.dropped().all(|d| d.detail.contains("CAST")));
    assert!(!holds(&g, &unique("u", &["id"])));
    assert!(!holds(&g, &not_null("u", "id")));
}

#[test]
fn an_unprojected_scope_column_drops_a_scoped_fact() {
    let scoped = Fact::unique("t")
        .columns(["id"])
        .filter(Predicate::eq(col("status"), lit("open")))
        .build()
        .unwrap();
    let mut g = graph_with([scoped]);
    let report = run(
        &mut g,
        vec![ProjectStep::new("t", "u").column("id", "id").into()],
    );
    assert_eq!(reasons(&report), vec![DropReason::ScopeNotCarried]);
}

#[test]
fn a_row_predicate_keeps_the_conjuncts_that_survive() {
    let p = Fact::row_predicate(
        "t",
        Predicate::all([
            Predicate::gt(col("a"), lit(0)),
            Predicate::gt(col("hidden"), lit(0)),
        ]),
    )
    .build()
    .unwrap();
    let mut g = graph_with([p]);
    run(
        &mut g,
        vec![ProjectStep::new("t", "u").column("x", "a").into()],
    );
    let expect = Fact::row_predicate("u", Predicate::gt(col("x"), lit(0)))
        .build()
        .unwrap();
    assert!(holds(&g, &expect));
}

#[test]
fn unknown_and_custom_facts_are_never_forwarded() {
    let custom = Fact::custom("acme/monotone")
        .scope(Scope::all("t"))
        .build()
        .unwrap();
    let mut g = graph_with([custom]);
    let report = run(
        &mut g,
        vec![ProjectStep::new("t", "u").column("a", "a").into()],
    );
    assert_eq!(reasons(&report), vec![DropReason::UnknownFactKind]);
}

// ------------------------------------------------------------------ filters

fn inclusion(child: &str, parent: &str) -> Fact {
    Fact::inclusion(child, ["k"])
        .references(parent, ["k"])
        .build()
        .unwrap()
}

#[test]
fn filtering_the_child_preserves_an_inclusion() {
    let inc = inclusion("orders", "customers");
    let mut g = graph_with([inc]);
    let report = run(
        &mut g,
        vec![FilterStep::where_clause("orders", "recent", Predicate::gt(col("k"), lit(5))).into()],
    );
    assert!(report.dropped().next().is_none());
    assert!(holds(&g, &inclusion("recent", "customers")));
}

#[test]
fn filtering_the_parent_may_destroy_an_inclusion() {
    let inc = inclusion("orders", "customers");
    let mut g = graph_with([inc.clone()]);
    let report = run(
        &mut g,
        vec![FilterStep::where_clause(
            "customers",
            "active",
            Predicate::eq(col("status"), lit("active")),
        )
        .into()],
    );
    assert_eq!(
        reasons(&report),
        vec![DropReason::ParentFilterMayDestroyInclusion]
    );
    assert!(!holds(&g, &inclusion("orders", "active")));
    assert!(holds(&g, &inc));
}

#[test]
fn a_parent_filter_survives_when_the_child_already_guarantees_it_on_the_key() {
    // orders[k > 0] in customers[k]; customers filtered by k > 0 keeps every match.
    let inc = Fact::inclusion("orders", ["k"])
        .child_filter(Predicate::gt(col("k"), lit(0)))
        .references("customers", ["k"])
        .build()
        .unwrap();
    let mut g = graph_with([inc]);
    let report = run(
        &mut g,
        vec![FilterStep::where_clause("customers", "pos", Predicate::gt(col("k"), lit(0))).into()],
    );
    assert!(
        report.dropped().next().is_none(),
        "{:?}",
        report.dropped().collect::<Vec<_>>()
    );
    let expect = Fact::inclusion("orders", ["k"])
        .child_filter(Predicate::gt(col("k"), lit(0)))
        .references("pos", ["k"])
        .build()
        .unwrap();
    assert!(holds(&g, &expect));
}

#[test]
fn a_parent_filter_on_a_non_key_column_or_an_incomplete_filter_is_not_rescued() {
    let inc = Fact::inclusion("orders", ["k"])
        .child_filter(Predicate::gt(col("k"), lit(0)))
        .references("customers", ["k"])
        .build()
        .unwrap();
    // Reads a non-key column.
    let mut g = graph_with([inc.clone()]);
    let r = run(
        &mut g,
        vec![
            FilterStep::where_clause("customers", "p", Predicate::gt(col("other"), lit(0))).into(),
        ],
    );
    assert_eq!(
        reasons(&r),
        vec![DropReason::ParentFilterMayDestroyInclusion]
    );
    // The step also drops rows the predicate does not describe.
    let mut g = graph_with([inc.clone()]);
    let r = run(
        &mut g,
        vec![
            FilterStep::where_clause("customers", "p", Predicate::gt(col("k"), lit(0)))
                .incomplete()
                .into(),
        ],
    );
    assert_eq!(
        reasons(&r),
        vec![DropReason::ParentFilterMayDestroyInclusion]
    );
    // A different condition on the key.
    let mut g = graph_with([inc]);
    let r = run(
        &mut g,
        vec![FilterStep::where_clause("customers", "p", Predicate::gt(col("k"), lit(10))).into()],
    );
    assert_eq!(
        reasons(&r),
        vec![DropReason::ParentFilterMayDestroyInclusion]
    );
}

#[test]
fn a_self_inclusion_keeps_its_child_side_against_the_unfiltered_parent() {
    let inc = Fact::inclusion("t", ["a"])
        .references("t", ["b"])
        .build()
        .unwrap();
    let mut g = graph_with([inc]);
    run(
        &mut g,
        vec![FilterStep::where_clause("t", "u", Predicate::gt(col("a"), lit(0))).into()],
    );
    let expect = Fact::inclusion("u", ["a"])
        .references("t", ["b"])
        .build()
        .unwrap();
    assert!(holds(&g, &expect));
}

#[test]
fn a_filter_keeps_uniqueness_dependencies_and_conditions() {
    let facts = [
        unique("t", &["a"]),
        Fact::functional_dependency("t", ["a"], ["b"])
            .build()
            .unwrap(),
        Fact::row_predicate("t", Predicate::gt(col("b"), lit(0)))
            .build()
            .unwrap(),
        not_null("t", "a"),
    ];
    let mut g = graph_with(facts);
    let r = run(
        &mut g,
        vec![FilterStep::where_clause("t", "u", Predicate::lt(col("b"), lit(9))).into()],
    );
    assert!(r.dropped().next().is_none());
    assert!(holds(&g, &unique("u", &["a"])));
    assert!(holds(
        &g,
        &Fact::functional_dependency("u", ["a"], ["b"])
            .build()
            .unwrap()
    ));
    assert!(holds(
        &g,
        &Fact::row_predicate("u", Predicate::gt(col("b"), lit(0)))
            .build()
            .unwrap()
    ));
    // The strengthened condition is its own fact next to the old one.
    assert!(holds(
        &g,
        &Fact::row_predicate("u", Predicate::lt(col("b"), lit(9)))
            .build()
            .unwrap()
    ));
}

#[test]
fn where_derives_not_null_only_when_the_predicate_rejects_null() {
    let cases: Vec<(Predicate, Vec<&str>)> = vec![
        (Predicate::gt(col("x"), lit(0)), vec!["x"]),
        (Predicate::eq(col("x"), col("y")), vec!["x", "y"]),
        (Predicate::is_not_null(col("x")), vec!["x"]),
        (Predicate::in_list(col("x"), [1, 2]), vec!["x"]),
        (Predicate::not_distinct(col("x"), lit(3)), vec!["x"]),
        // Does not reject NULL.
        (Predicate::is_null(col("x")), vec![]),
        (Predicate::distinct(col("x"), lit(3)), vec![]),
        (Predicate::not_distinct(col("x"), col("y")), vec![]),
        (Predicate::not_distinct(col("x"), lit(Value::Null)), vec![]),
        // NOT (x > 0) is TRUE only when x > 0 is FALSE: x is not NULL either.
        (Predicate::gt(col("x"), lit(0)).negate(), vec!["x"]),
        // A disjunction only guarantees what every branch guarantees.
        (
            Predicate::any([
                Predicate::gt(col("x"), lit(0)),
                Predicate::gt(col("y"), lit(0)),
            ]),
            vec![],
        ),
        (
            Predicate::any([
                Predicate::gt(col("x"), lit(0)),
                Predicate::lt(col("x"), lit(-5)),
            ]),
            vec!["x"],
        ),
        (
            Predicate::all([
                Predicate::gt(col("x"), lit(0)),
                Predicate::is_null(col("y")),
            ]),
            vec!["x"],
        ),
        // NOT IN () is TRUE even for NULL.
        (
            Predicate::In {
                term: col("x"),
                values: vec![Value::Int(1)],
            }
            .negate(),
            vec!["x"],
        ),
    ];
    for (predicate, expected) in cases {
        let mut g = FactGraph::new();
        g.assume(not_null("other", "z")).unwrap();
        run(
            &mut g,
            vec![FilterStep::where_clause("t", "u", predicate.clone()).into()],
        );
        for c in ["x", "y"] {
            assert_eq!(
                holds(&g, &not_null("u", c)),
                expected.contains(&c),
                "predicate {predicate} column {c}"
            );
        }
    }
}

#[test]
fn where_with_an_equality_makes_the_column_constant() {
    let mut g = FactGraph::new();
    g.assume(not_null("other", "z")).unwrap();
    run(
        &mut g,
        vec![FilterStep::where_clause("t", "u", Predicate::eq(col("kind"), lit("a"))).into()],
    );
    let constant = Fact::functional_dependency("u", Vec::<&str>::new(), ["kind"])
        .build()
        .unwrap();
    assert!(holds(&g, &constant));
    assert!(holds(&g, &not_null("u", "kind")));
}

#[test]
fn distinct_makes_the_whole_row_unique_and_keeps_input_facts() {
    let mut g = graph_with([not_null("t", "a")]);
    run(
        &mut g,
        vec![FilterStep::subset("t", "u")
            .distinct_over(["a", "b"])
            .into()],
    );
    assert!(holds(&g, &unique("u", &["a", "b"])));
    assert!(holds(&g, &not_null("u", "a")));
    assert!(!holds(&g, &unique("u", &["a"])));
}

#[test]
fn an_unmodeled_subset_keeps_only_what_a_subset_keeps() {
    let mut g = graph_with([
        unique("t", &["a"]),
        inclusion("t", "p"),
        inclusion("p", "t"),
    ]);
    let r = run(&mut g, vec![FilterStep::subset("t", "u").into()]);
    assert!(holds(&g, &unique("u", &["a"])));
    assert!(holds(&g, &inclusion("u", "p")));
    assert!(!holds(&g, &inclusion("p", "u")));
    assert_eq!(
        reasons(&r),
        vec![DropReason::ParentFilterMayDestroyInclusion]
    );
}

#[test]
fn bag_inclusion_into_a_filtered_parent_is_dropped_and_child_side_stays_bag() {
    let bag = Fact::inclusion("c", ["k"])
        .references("p", ["k"])
        .bag()
        .build()
        .unwrap();
    let mut g = graph_with([bag]);
    run(&mut g, vec![FilterStep::subset("c", "c2").into()]);
    let expect = Fact::inclusion("c2", ["k"])
        .references("p", ["k"])
        .bag()
        .build()
        .unwrap();
    assert!(holds(&g, &expect));
}

// ------------------------------------------------------------------ grouping

#[test]
fn group_by_creates_a_key_and_a_dependency() {
    let mut g = graph_with([not_null("t", "k")]);
    let step = GroupStep::new("t", "agg")
        .key(GroupKey::column("k", "key"))
        .aggregate("total")
        .aggregate("n");
    let r = run(&mut g, vec![step.into()]);
    assert!(r.dropped().next().is_none());
    let key = Fact::unique("agg")
        .columns(["key"])
        .matching(Matching::NullSafe)
        .build()
        .unwrap();
    assert!(holds(&g, &key));
    assert!(holds(
        &g,
        &Fact::functional_dependency("agg", ["key"], ["total", "n"])
            .build()
            .unwrap()
    ));
    assert!(holds(&g, &not_null("agg", "key")));
}

#[test]
fn a_composite_group_key_is_unique_only_when_every_part_is_selected() {
    let mut g = graph_with([not_null("other", "z")]);
    let both = GroupStep::new("t", "a1")
        .key(GroupKey::column("a", "a"))
        .key(GroupKey::column("b", "b"))
        .aggregate("n");
    let hidden = GroupStep::new("t", "a2")
        .key(GroupKey::column("a", "a"))
        .key(GroupKey::hidden(Some(Column::new("b"))))
        .aggregate("n");
    run(&mut g, vec![both.into(), hidden.into()]);
    assert!(holds(&g, &unique("a1", &["a", "b"])));
    assert!(!holds(&g, &unique("a2", &["a"])));
    assert!(!holds(
        &g,
        &Fact::functional_dependency("a2", ["a"], ["n"])
            .build()
            .unwrap()
    ));
}

#[test]
fn group_by_an_expression_is_unique_on_its_output() {
    let mut g = graph_with([not_null("other", "z")]);
    run(
        &mut g,
        vec![GroupStep::new("t", "agg")
            .key(GroupKey::expression("day"))
            .aggregate("n")
            .into()],
    );
    assert!(holds(&g, &unique("agg", &["day"])));
}

#[test]
fn grouping_drops_facts_about_aggregated_and_non_key_columns() {
    let facts = [
        not_null("t", "amount"),
        unique("t", &["amount"]),
        Fact::row_predicate("t", Predicate::gt(col("amount"), lit(0)))
            .build()
            .unwrap(),
        Fact::row_predicate("t", Predicate::gt(col("k"), lit(0)))
            .build()
            .unwrap(),
        Fact::functional_dependency("t", ["k"], ["amount"])
            .build()
            .unwrap(),
        unique("t", &["k"]),
    ];
    let mut g = graph_with(facts);
    let r = run(
        &mut g,
        vec![GroupStep::new("t", "agg")
            .key(GroupKey::column("k", "k"))
            .aggregate("total")
            .into()],
    );
    // amount-facts and the FD onto amount stop; k-facts continue.
    assert_eq!(r.dropped().count(), 4);
    assert!(r.dropped().all(|d| d.reason == DropReason::HiddenColumn));
    assert!(holds(
        &g,
        &Fact::row_predicate("agg", Predicate::gt(col("k"), lit(0)))
            .build()
            .unwrap()
    ));
    assert!(holds(&g, &unique("agg", &["k"])));
}

#[test]
fn scoped_facts_over_keys_survive_grouping_and_over_other_columns_do_not() {
    let on_key = Fact::not_null("t", "k")
        .filter(Predicate::gt(col("k"), lit(0)))
        .build()
        .unwrap();
    let on_other = Fact::not_null("t", "k")
        .filter(Predicate::gt(col("v"), lit(0)))
        .build()
        .unwrap();
    let mut g = graph_with([on_key, on_other]);
    let r = run(
        &mut g,
        vec![GroupStep::new("t", "agg")
            .key(GroupKey::column("k", "k"))
            .aggregate("n")
            .into()],
    );
    assert_eq!(reasons(&r), vec![DropReason::ScopeNotCarried]);
    let expect = Fact::not_null("agg", "k")
        .filter(Predicate::gt(col("k"), lit(0)))
        .build()
        .unwrap();
    assert!(holds(&g, &expect));
}

#[test]
fn a_key_subset_unique_survives_grouping_by_more_columns() {
    let mut g = graph_with([unique("t", &["a"])]);
    run(
        &mut g,
        vec![GroupStep::new("t", "agg")
            .key(GroupKey::column("a", "a"))
            .key(GroupKey::column("b", "b"))
            .aggregate("n")
            .into()],
    );
    assert!(holds(&g, &unique("agg", &["a"])));
    assert!(holds(&g, &unique("agg", &["a", "b"])));
}

#[test]
fn a_global_aggregate_is_one_row_so_everything_is_constant() {
    let mut g = graph_with([unique("t", &["a"])]);
    let r = run(
        &mut g,
        vec![GroupStep::new("t", "agg")
            .aggregate("n")
            .aggregate("s")
            .into()],
    );
    assert!(holds(
        &g,
        &Fact::functional_dependency("agg", Vec::<&str>::new(), ["n", "s"])
            .build()
            .unwrap()
    ));
    assert!(!holds(&g, &unique("agg", &["n"])));
    assert_eq!(r.dropped().count(), 1);
}

#[test]
fn bag_inclusion_from_a_grouped_parent_weakens_to_a_set_inclusion() {
    let bag = Fact::inclusion("c", ["k"])
        .references("t", ["k"])
        .bag()
        .build()
        .unwrap();
    let mut g = graph_with([bag]);
    run(
        &mut g,
        vec![GroupStep::new("t", "agg")
            .key(GroupKey::column("k", "k"))
            .aggregate("n")
            .into()],
    );
    let set = Fact::inclusion("c", ["k"])
        .references("agg", ["k"])
        .build()
        .unwrap();
    let bag_out = Fact::inclusion("c", ["k"])
        .references("agg", ["k"])
        .bag()
        .build()
        .unwrap();
    assert!(holds(&g, &set));
    assert!(!holds(&g, &bag_out));
}

// ------------------------------------------------------------------ unions

fn union_of(branches: &[(&str, Vec<&str>)]) -> Step {
    let mut u = UnionStep::new("u", ["k", "v"]);
    for (rel, cols) in branches {
        u = u.branch(*rel, cols.iter().copied());
    }
    u.into()
}

#[test]
fn union_not_null_is_the_intersection() {
    let mut g = graph_with([not_null("a", "k"), not_null("b", "key"), not_null("a", "v")]);
    let r = run(
        &mut g,
        vec![union_of(&[
            ("a", vec!["k", "v"]),
            ("b", vec!["key", "val"]),
        ])],
    );
    assert!(holds(&g, &not_null("u", "k")));
    assert!(!holds(&g, &not_null("u", "v")));
    assert_eq!(reasons(&r), vec![DropReason::BranchMissing]);
}

#[test]
fn union_row_condition_is_the_disjunction_of_the_branches() {
    let mut g = graph_with([
        Fact::row_predicate("a", Predicate::lt(col("k"), lit(0)))
            .build()
            .unwrap(),
        Fact::row_predicate("b", Predicate::gt(col("key"), lit(10)))
            .build()
            .unwrap(),
    ]);
    run(
        &mut g,
        vec![union_of(&[
            ("a", vec!["k", "v"]),
            ("b", vec!["key", "val"]),
        ])],
    );
    let expect = Fact::row_predicate(
        "u",
        Predicate::any([
            Predicate::lt(col("k"), lit(0)),
            Predicate::gt(col("k"), lit(10)),
        ]),
    )
    .build()
    .unwrap();
    assert!(holds(&g, &expect));
    // Neither side's condition alone holds of the union.
    assert!(!holds(
        &g,
        &Fact::row_predicate("u", Predicate::lt(col("k"), lit(0)))
            .build()
            .unwrap()
    ));
}

#[test]
fn a_branch_without_a_condition_makes_the_disjunction_vacuous() {
    let mut g = graph_with([Fact::row_predicate("a", Predicate::lt(col("k"), lit(0)))
        .build()
        .unwrap()]);
    let r = run(
        &mut g,
        vec![union_of(&[("a", vec!["k", "v"]), ("b", vec!["k", "v"])])],
    );
    assert_eq!(reasons(&r), vec![DropReason::BranchMissing]);
}

#[test]
fn the_disjunction_of_permitted_conditions_is_permitted() {
    let mut g = graph_with([
        Fact::row_predicate("a", Predicate::lt(col("k"), lit(0)))
            .unknown_permitted()
            .build()
            .unwrap(),
        Fact::row_predicate("b", Predicate::gt(col("k"), lit(10)))
            .build()
            .unwrap(),
    ]);
    run(
        &mut g,
        vec![union_of(&[("a", vec!["k", "v"]), ("b", vec!["k", "v"])])],
    );
    let expect = Fact::row_predicate(
        "u",
        Predicate::any([
            Predicate::lt(col("k"), lit(0)),
            Predicate::gt(col("k"), lit(10)),
        ]),
    )
    .unknown_permitted()
    .build()
    .unwrap();
    assert!(holds(&g, &expect));
}

#[test]
fn union_unique_needs_unique_branches_and_provable_disjointness() {
    // Both unique, nothing says they are disjoint.
    let mut g = graph_with([unique("a", &["k"]), unique("b", &["k"])]);
    let r = run(
        &mut g,
        vec![union_of(&[("a", vec!["k", "v"]), ("b", vec!["k", "v"])])],
    );
    assert!(!holds(&g, &unique("u", &["k"])));
    assert!(r
        .dropped()
        .all(|d| d.reason == DropReason::BranchesNotDisjoint));
    assert_eq!(r.dropped().count(), 2);

    // Disjoint on the key, but a branch is not unique: disjoint branches can have internal duplicates.
    let disjoint = |rel: &str, lo: i64, hi: i64| {
        Fact::row_predicate(
            rel,
            Predicate::all([
                Predicate::ge(col("k"), lit(lo)),
                Predicate::lt(col("k"), lit(hi)),
            ]),
        )
        .build()
        .unwrap()
    };
    let mut g = graph_with([
        unique("a", &["k"]),
        disjoint("a", 0, 10),
        disjoint("b", 10, 20),
    ]);
    let r = run(
        &mut g,
        vec![union_of(&[("a", vec!["k", "v"]), ("b", vec!["k", "v"])])],
    );
    assert!(!holds(&g, &unique("u", &["k"])));
    assert!(r.dropped().any(|d| d.reason == DropReason::BranchMissing));

    // Both unique and disjoint on the key: unique, with the row conditions as premises.
    let mut g = graph_with([
        unique("a", &["k"]),
        unique("b", &["k"]),
        disjoint("a", 0, 10),
        disjoint("b", 10, 20),
    ]);
    let r = run(
        &mut g,
        vec![union_of(&[("a", vec!["k", "v"]), ("b", vec!["k", "v"])])],
    );
    let key = unique("u", &["k"]);
    assert!(holds(&g, &key));
    let d = &g.derivations(&key.id())[0];
    assert_eq!(d.rule, "union/unique_disjoint");
    assert_eq!(d.premises.len(), 4);
    assert!(r
        .dropped()
        .all(|d| d.reason != DropReason::BranchesNotDisjoint));
    // Removing one disjointness premise loses the key.
    let lost = g.lost_without(&[disjoint("b", 10, 20).id()]).unwrap();
    assert!(lost.contains(&key.id()));
}

#[test]
fn disjointness_must_be_on_the_key_not_on_another_column() {
    // kind differs between branches, but the key is id: id values can repeat across branches.
    let kind = |rel: &str, v: &str| {
        Fact::row_predicate(rel, Predicate::eq(col("kind"), lit(v)))
            .build()
            .unwrap()
    };
    let mut g = graph_with([
        unique("a", &["id"]),
        unique("b", &["id"]),
        kind("a", "x"),
        kind("b", "y"),
    ]);
    let step = UnionStep::new("u", ["id", "kind"])
        .branch("a", ["id", "kind"])
        .branch("b", ["id", "kind"]);
    run(&mut g, vec![step.clone().into()]);
    assert!(!holds(&g, &unique("u", &["id"])));
    // Keyed by (kind, id) the branches are disjoint, and a superset of a key is a key.
    assert!(holds(&g, &unique("u", &["id", "kind"])));
}

#[test]
fn union_distinct_is_unique_on_every_column() {
    let mut g = graph_with([not_null("a", "k")]);
    run(
        &mut g,
        vec![UnionStep::new("u", ["k", "v"])
            .branch("a", ["k", "v"])
            .branch("b", ["k", "v"])
            .distinct()
            .into()],
    );
    assert!(holds(&g, &unique("u", &["k", "v"])));
    assert!(!holds(&g, &unique("u", &["k"])));
}

#[test]
fn union_inclusion_needs_every_branch_as_child_but_one_branch_as_parent() {
    // Child side: both branches reference the same parent.
    let mut g = graph_with([
        Fact::inclusion("a", ["k"])
            .references("dim", ["id"])
            .build()
            .unwrap(),
        Fact::inclusion("b", ["k"])
            .references("dim", ["id"])
            .build()
            .unwrap(),
    ]);
    run(
        &mut g,
        vec![union_of(&[("a", vec!["k", "v"]), ("b", vec!["k", "v"])])],
    );
    assert!(holds(
        &g,
        &Fact::inclusion("u", ["k"])
            .references("dim", ["id"])
            .build()
            .unwrap()
    ));

    // Only one branch does: nothing for the union.
    let mut g = graph_with([Fact::inclusion("a", ["k"])
        .references("dim", ["id"])
        .build()
        .unwrap()]);
    let r = run(
        &mut g,
        vec![union_of(&[("a", vec!["k", "v"]), ("b", vec!["k", "v"])])],
    );
    assert!(!holds(
        &g,
        &Fact::inclusion("u", ["k"])
            .references("dim", ["id"])
            .build()
            .unwrap()
    ));
    assert_eq!(reasons(&r), vec![DropReason::BranchMissing]);

    // Parent side: one branch is enough, and bag containment survives.
    let bag = Fact::inclusion("c", ["k"])
        .references("a", ["k"])
        .bag()
        .build()
        .unwrap();
    let mut g = graph_with([bag]);
    run(
        &mut g,
        vec![union_of(&[("a", vec!["k", "v"]), ("b", vec!["k", "v"])])],
    );
    assert!(holds(
        &g,
        &Fact::inclusion("c", ["k"])
            .references("u", ["k"])
            .bag()
            .build()
            .unwrap()
    ));
}

#[test]
fn union_bag_inclusion_as_child_weakens_to_set() {
    let bag = |c: &str| {
        Fact::inclusion(c, ["k"])
            .references("dim", ["id"])
            .bag()
            .build()
            .unwrap()
    };
    let mut g = graph_with([bag("a"), bag("b")]);
    run(
        &mut g,
        vec![union_of(&[("a", vec!["k", "v"]), ("b", vec!["k", "v"])])],
    );
    assert!(holds(
        &g,
        &Fact::inclusion("u", ["k"])
            .references("dim", ["id"])
            .build()
            .unwrap()
    ));
    assert!(!holds(
        &g,
        &Fact::inclusion("u", ["k"])
            .references("dim", ["id"])
            .bag()
            .build()
            .unwrap()
    ));
}

#[test]
fn union_drops_dependencies_and_reports_a_malformed_step() {
    let fd = |r: &str| {
        Fact::functional_dependency(r, ["k"], ["v"])
            .build()
            .unwrap()
    };
    let mut g = graph_with([fd("a"), fd("b")]);
    let r = run(
        &mut g,
        vec![union_of(&[("a", vec!["k", "v"]), ("b", vec!["k", "v"])])],
    );
    assert_eq!(reasons(&r), vec![DropReason::NotCarriedByStep; 2]);

    let mut g = graph_with([unique("a", &["k"])]);
    let bad = UnionStep::new("u", ["k"])
        .branch("a", ["k"])
        .branch("a", ["k"]);
    let r = run(&mut g, vec![bad.into()]);
    assert_eq!(reasons(&r), vec![DropReason::InvalidStep]);
}

#[test]
fn a_one_branch_union_is_a_renaming() {
    let mut g = graph_with([unique("a", &["x"])]);
    run(
        &mut g,
        vec![UnionStep::new("u", ["k"]).branch("a", ["x"]).into()],
    );
    assert!(holds(&g, &unique("u", &["k"])));
}

// ------------------------------------------------------------------ joins, opaque, cycles

#[test]
fn the_conservative_join_placeholder_drops_everything_and_a_registered_rule_wins() {
    let mut g = graph_with([unique("l", &["k"]), unique("r", &["k"])]);
    let join = JoinStep::new("j", JoinKind::Inner, "l", "r")
        .on("k", "k")
        .left_column("k", "k")
        .right_column("rk", "k");
    // The conservative placeholder is no longer a default; it can still be registered.
    let mut plan0 = PropagationPlan::new();
    plan0.push(join.clone());
    let r = Propagator::new()
        .with_rule(JoinPlaceholderRule)
        .run(&plan0, &mut g);
    assert_eq!(reasons(&r), vec![DropReason::JoinNotModeled; 2]);

    // A registered rule runs ahead of the default.
    struct KeepLeftKey;
    impl PropagationRule for KeepLeftKey {
        fn name(&self) -> &'static str {
            "join/test"
        }
        fn handles(&self, step: &Step) -> bool {
            matches!(step, Step::Join(_))
        }
        fn propagate(&self, step: &Step, inputs: &[InputFact], out: &mut Outcome) {
            let Step::Join(j) = step else { return };
            for f in inputs {
                if let Fact::Unique(u) = &f.fact {
                    if u.scope.relation == j.left.relation {
                        out.derive(
                            Fact::unique(j.output.clone())
                                .columns(["k"])
                                .build()
                                .unwrap(),
                            "join/test_key",
                            [f.id.clone()],
                        );
                        continue;
                    }
                }
                out.drop_fact(f.id.clone(), DropReason::JoinNotModeled, "test");
            }
        }
    }
    let mut g = graph_with([unique("l", &["k"]), unique("r", &["k"])]);
    let mut plan = PropagationPlan::new();
    plan.push(join);
    let report = Propagator::new().with_rule(KeepLeftKey).run(&plan, &mut g);
    assert!(holds(&g, &unique("j", &["k"])));
    assert_eq!(report.steps[0].rule, "join/test");
    assert_eq!(report.dropped().count(), 1);
}

#[test]
fn an_incremental_or_unmodeled_step_is_a_boundary() {
    let mut g = graph_with([unique("raw", &["id"])]);
    let r = run(
        &mut g,
        vec![
            OpaqueStep::new(["raw"], "inc", OpaqueKind::Incremental, "merge on id").into(),
            ProjectStep::new("inc", "down").column("id", "id").into(),
            OpaqueStep::new(["raw"], "x", OpaqueKind::Unmodeled, "INTERSECT").into(),
        ],
    );
    assert_eq!(
        reasons(&r),
        vec![DropReason::IncrementalBoundary, DropReason::UnmodeledStep]
    );
    assert!(!holds(&g, &unique("inc", &["id"])));
    assert!(!holds(&g, &unique("down", &["id"])));
}

#[test]
fn an_incremental_model_with_its_own_assumed_key_feeds_downstream() {
    // The contract on the incremental table itself (issue #77's business) is an assumption and
    // flows on; nothing flows through the boundary.
    let mut g = graph_with([unique("raw", &["id"]), unique("inc", &["id"])]);
    run(
        &mut g,
        vec![
            OpaqueStep::new(["raw"], "inc", OpaqueKind::Incremental, "merge").into(),
            ProjectStep::new("inc", "down").column("k", "id").into(),
        ],
    );
    assert!(holds(&g, &unique("down", &["k"])));
    let lost = g.lost_without(&[unique("inc", &["id"]).id()]).unwrap();
    assert!(lost.contains(&unique("down", &["k"]).id()));
}

#[test]
fn steps_run_in_dependency_order_whatever_order_they_are_listed_in() {
    let mut g = graph_with([unique("a", &["x"])]);
    let r = run(
        &mut g,
        vec![
            ProjectStep::new("c", "d").column("x", "x").into(),
            ProjectStep::new("b", "c").column("x", "x").into(),
            ProjectStep::new("a", "b").column("x", "x").into(),
        ],
    );
    assert!(holds(&g, &unique("d", &["x"])));
    let order: Vec<&str> = r.steps.iter().map(|s| s.output.as_str()).collect();
    assert_eq!(order, vec!["b", "c", "d"]);
}

#[test]
fn a_cycle_is_skipped_and_downstream_still_runs() {
    let mut g = graph_with([unique("src", &["id"]), unique("a", &["id"])]);
    let r = run(
        &mut g,
        vec![
            ProjectStep::new("src", "a").column("id", "id").into(),
            ProjectStep::new("b", "a2").column("id", "id").into(),
            // a <-> a2 cycle
            ProjectStep::new("a2", "b").column("id", "id").into(),
            // downstream of the cycle, reading an assumed relation
            ProjectStep::new("a", "down").column("id", "id").into(),
        ],
    );
    // `src -> a` runs; `b -> a2 -> b` is a cycle.
    let skipped: Vec<_> = r
        .skipped
        .iter()
        .map(|s| (s.output.as_str(), s.reason))
        .collect();
    assert_eq!(
        skipped,
        vec![("a2", SkipReason::Cycle), ("b", SkipReason::Cycle)]
    );
    assert!(holds(&g, &unique("down", &["id"])));
}

#[test]
fn a_model_reading_itself_and_a_doubly_produced_relation_are_skipped() {
    let mut g = graph_with([unique("t", &["id"])]);
    let r = run(
        &mut g,
        vec![
            ProjectStep::new("t", "t").column("id", "id").into(),
            ProjectStep::new("t", "dup").column("id", "id").into(),
            ProjectStep::new("t", "dup").column("id", "id").into(),
        ],
    );
    assert_eq!(r.steps.len(), 0);
    assert_eq!(r.skipped.len(), 3);
    assert!(r
        .skipped
        .iter()
        .any(|s| s.reason == SkipReason::MultipleProducers));
    assert!(r.skipped.iter().any(|s| s.reason == SkipReason::Cycle));
}

// ------------------------------------------------------------------ assumptions and explanations

#[test]
fn derived_facts_inherit_assumptions_and_can_be_lost() {
    let key = unique("raw", &["id"]);
    let mut g = graph_with([key.clone()]);
    let plan = PropagationPlan::new()
        .with_step(FilterStep::where_clause(
            "raw",
            "f",
            Predicate::gt(col("id"), lit(0)),
        ))
        .with_step(ProjectStep::new("f", "stg").column("k", "id"));
    let trace = Propagator::new().run(&plan, &mut g);
    let end = unique("stg", &["k"]);
    assert!(holds(&g, &end));
    assert!(g.lost_without(&[key.id()]).unwrap().contains(&end.id()));
    // What the step guarantees itself does not depend on the contract.
    let step_fact = not_null("stg", "k");
    assert!(holds(&g, &step_fact));
    assert!(!g
        .lost_without(&[key.id()])
        .unwrap()
        .contains(&step_fact.id()));

    // Admission: a declared (unverified) key makes everything derived from it conditional.
    let mut evidence = EvidenceTable::new();
    evidence
        .attach_to(&key, Evidence::declared("contracts/raw.yml"))
        .unwrap();
    let plain = admit(
        &g,
        &evidence,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    );
    assert!(!plain.admitted().contains(&end.id()));
    assert!(!plain.authorizes(&step_fact.id()));
    let report = trace.admit_with_plan(
        &plan,
        &g,
        &evidence,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    );
    assert!(report
        .decision(&end.id())
        .is_some_and(|d| d.status == Status::Admitted));
    assert!(!report.authorizes(&end.id()));
    assert!(report.authorizes(&step_fact.id()));
    assert_eq!(report.conditions(&end.id()), report.conditions(&key.id()));
    assert!(report
        .explain(&g, &end.id())
        .unwrap()
        .steps
        .iter()
        .flat_map(|step| &step.derivations)
        .all(|d| d.admitted));
    let strict = trace.admit_with_plan(
        &plan,
        &g,
        &evidence,
        SelectionPolicy::strict(),
        &AdmissionContext::new(),
    );
    assert!(!strict.admitted().contains(&end.id()));
    assert!(strict.authorizes(&step_fact.id()));
}

#[test]
fn alternative_derivations_keep_a_fact_alive() {
    // unique(u.k) follows from the key of either input of a union with one branch... use two paths:
    // the same output key reached by renaming and, independently, assumed by the author.
    let mut g = graph_with([unique("raw", &["id"])]);
    run(
        &mut g,
        vec![ProjectStep::new("raw", "stg").column("k", "id").into()],
    );
    let given = unique("stg", &["k"]);
    g.assume(given.clone()).unwrap();
    assert!(!g
        .lost_without(&[unique("raw", &["id"]).id()])
        .unwrap()
        .contains(&given.id()));
    assert!(g.derivations(&given.id()).len() == 1 && g.is_given(&given.id()));
}

#[test]
fn running_twice_changes_nothing() {
    let mut g = graph_with([unique("raw", &["id"]), not_null("raw", "id")]);
    let steps = vec![
        Step::from(FilterStep::where_clause(
            "raw",
            "f",
            Predicate::gt(col("id"), lit(0)),
        )),
        Step::from(ProjectStep::new("f", "stg").column("k", "id")),
        Step::from(
            GroupStep::new("stg", "agg")
                .key(GroupKey::column("k", "k"))
                .aggregate("n"),
        ),
    ];
    let first = run(&mut g, steps.clone());
    let snapshot = serde_json::to_string(&g).unwrap();
    let second = run(&mut g, steps);
    assert_eq!(serde_json::to_string(&g).unwrap(), snapshot);
    assert_eq!(first.steps.len(), second.steps.len());
    // The serialized graph reloads and keeps the propagated facts.
    let reloaded: FactGraph = serde_json::from_str(&snapshot).unwrap();
    assert_eq!(reloaded, g);
}

#[test]
fn the_report_lists_the_exact_premises_of_every_derivation() {
    let mut g = graph_with([unique("raw", &["id"])]);
    let r = run(
        &mut g,
        vec![ProjectStep::new("raw", "stg").column("k", "id").into()],
    );
    assert_eq!(r.steps.len(), 1);
    let d = &r.steps[0].derived[0];
    assert_eq!(d.rule, "project/unique");
    assert_eq!(d.premises, vec![unique("raw", &["id"]).id()]);
    assert!(r.refused().next().is_none());
}

#[test]
fn facts_about_unrelated_relations_are_left_alone() {
    let mut g = graph_with([unique("elsewhere", &["x"])]);
    let r = run(
        &mut g,
        vec![ProjectStep::new("raw", "stg").column("k", "id").into()],
    );
    assert_eq!(r.steps[0].derived.len(), 0);
    assert_eq!(r.dropped().count(), 0);
    assert_eq!(g.len(), 1);
}
