//! Join coverage, multiplicity, null extension and grain: scenarios and the query API.
//!
//! The property tests in `join_soundness.rs` check soundness against an executor; these tests
//! pin the behaviors the design rules call out and the answers downstream code relies on.

use kumosql_facts::propagation::*;
use kumosql_facts::*;

// ---------------------------------------------------------------------------------- builders

fn unique(rel: &str, cols: &[&str]) -> Fact {
    Fact::unique(rel)
        .columns(cols.iter().copied())
        .build()
        .unwrap()
}

fn not_null(rel: &str, c: &str) -> Fact {
    Fact::not_null(rel, c).build().unwrap()
}

fn fk(child: &str, cc: &[&str], parent: &str, pc: &[&str]) -> Fact {
    Fact::inclusion(child, cc.iter().copied())
        .references(parent, pc.iter().copied())
        .build()
        .unwrap()
}

fn fk_into(child: &str, cc: &[&str], parent: &str, pc: &[&str], parent_filter: Predicate) -> Fact {
    Fact::inclusion(child, cc.iter().copied())
        .references(parent, pc.iter().copied())
        .parent_filter(parent_filter)
        .build()
        .unwrap()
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

fn known(g: &FactGraph, f: &Fact) -> bool {
    g.fact(&f.id()).is_some()
}

/// `orders o <kind> customers c ON o.customer_id = c.id` exposing every column as `o_*`/`c_*`.
fn orders_customers(kind: JoinKind) -> JoinStep {
    JoinStep::new("j", kind, "orders", "customers")
        .on("customer_id", "id")
        .left_column("o_id", "id")
        .left_column("o_customer_id", "customer_id")
        .left_column("o_status", "status")
        .right_column("c_id", "id")
        .right_column("c_name", "name")
        .right_column("c_active", "active")
}

fn run(g: &mut FactGraph, step: JoinStep) -> PropagationReport {
    let mut plan = PropagationPlan::new();
    plan.push(step);
    Propagator::new().run(&plan, g)
}

fn analysis(g: &FactGraph, step: &JoinStep) -> JoinAnalysis {
    JoinAnalysis::from_graph(step, g)
}

fn lower_missing(a: &JoinAnalysis, side: Side) -> Missing {
    match &a.matches(side).lower {
        LowerBound::Zero { missing } => missing.clone(),
        other => panic!("expected no lower bound, got {other:?}"),
    }
}

fn dropped_reasons(r: &PropagationReport) -> Vec<DropReason> {
    r.dropped().map(|d| d.reason).collect()
}

// ---------------------------------------------------------------------------------- coverage

#[test]
fn coverage_needs_inclusion_not_null_and_the_join_columns() {
    let step = orders_customers(JoinKind::Inner);

    // Nothing known: the first missing premise is the inclusion, with a concrete suggestion.
    let a = analysis(&graph_with([unique("customers", &["id"])]), &step);
    assert_eq!(a.cardinality(Side::Left), Cardinality::ZeroOrOne);
    let m = lower_missing(&a, Side::Left);
    assert_eq!(m.kind, MissingKind::Inclusion);
    assert_eq!(
        m.fact.as_deref(),
        Some(
            &Fact::inclusion("orders", ["customer_id"])
                .references("customers", ["id"])
                .build()
                .unwrap()
        )
    );
    let f = a.preserves_rows(Side::Left);
    assert!(!f.holds);
    assert_eq!(f.missing.unwrap().kind, MissingKind::Inclusion);

    // The inclusion alone is not enough: `=` never matches NULL and a SQL-matching inclusion
    // exempts NULL child tuples.
    let inc = fk("orders", &["customer_id"], "customers", &["id"]);
    let g = graph_with([inc.clone(), unique("customers", &["id"])]);
    let a = analysis(&g, &step);
    let m = lower_missing(&a, Side::Left);
    assert_eq!(m.kind, MissingKind::NotNull);
    assert_eq!(m.fact.as_deref(), Some(&not_null("orders", "customer_id")));

    // With the child non-null: exactly one match, and the premises are exactly these facts.
    let nn = not_null("orders", "customer_id");
    let uq = unique("customers", &["id"]);
    let g = graph_with([inc.clone(), nn.clone(), uq.clone()]);
    let a = analysis(&g, &step);
    assert_eq!(a.cardinality(Side::Left), Cardinality::ExactlyOne);
    let f = a.preserves_rows(Side::Left);
    assert!(f.holds);
    assert_eq!(
        f.support.iter().collect::<std::collections::BTreeSet<_>>(),
        [inc.id(), nn.id()].iter().collect()
    );
    // The right side has no coverage: customers without orders vanish from an inner join.
    assert!(!a.preserves_rows(Side::Right).holds);
    assert_eq!(a.cardinality(Side::Right), Cardinality::Unknown);
}

#[test]
fn null_safe_inclusion_needs_non_null_only_on_the_joined_columns() {
    let step = orders_customers(JoinKind::Inner);
    let inc = Fact::inclusion("orders", ["customer_id", "status"])
        .references("customers", ["id", "name"])
        .matching(Matching::NullSafe)
        .build()
        .unwrap();
    // The join tests only `customer_id = id`; the inclusion pairs more columns and a NULL
    // `status` is matched NULL-safely by the parent, so only `customer_id` must be non-null.
    let g = graph_with([inc, not_null("orders", "customer_id")]);
    let a = analysis(&g, &step);
    assert!(matches!(
        a.matches(Side::Left).lower,
        LowerBound::AtLeastOne { .. }
    ));
}

#[test]
fn coverage_against_all_customers_is_not_coverage_against_active_customers() {
    let step =
        orders_customers(JoinKind::Left).with_right_condition(Predicate::eq(col("active"), lit(1)));
    let all = fk("orders", &["customer_id"], "customers", &["id"]);
    let g = graph_with([all, not_null("orders", "customer_id")]);
    let a = analysis(&g, &step);
    let m = lower_missing(&a, Side::Left);
    assert_eq!(m.kind, MissingKind::InclusionScope);
    // The suggestion is the scoped inclusion; with it, coverage holds.
    let suggested = *m.fact.unwrap();
    let Fact::Inclusion(inc) = &suggested else {
        panic!("expected an inclusion")
    };
    assert_eq!(inc.parent.filter, Predicate::eq(col("active"), lit(1)));
    let g = graph_with([suggested, not_null("orders", "customer_id")]);
    let a = analysis(&g, &step);
    assert!(matches!(
        a.matches(Side::Left).lower,
        LowerBound::AtLeastOne { .. }
    ));
}

#[test]
fn a_parent_row_condition_can_stand_in_for_the_scoped_inclusion() {
    // Every customer is active, so coverage against all customers is coverage against the
    // active ones.
    let step =
        orders_customers(JoinKind::Left).with_right_condition(Predicate::eq(col("active"), lit(1)));
    let rc = Fact::row_predicate("customers", Predicate::eq(col("active"), lit(1)))
        .build()
        .unwrap();
    let inc = fk("orders", &["customer_id"], "customers", &["id"]);
    let nn = not_null("orders", "customer_id");
    let g = graph_with([rc.clone(), inc.clone(), nn.clone()]);
    let a = analysis(&g, &step);
    let LowerBound::AtLeastOne { support } = &a.matches(Side::Left).lower else {
        panic!("{:?}", a.matches(Side::Left))
    };
    assert!(
        support.contains(&rc.id()) && support.contains(&inc.id()) && support.contains(&nn.id())
    );
}

#[test]
fn a_filtered_child_scope_gives_scoped_coverage_until_the_row_condition_is_known() {
    let step = orders_customers(JoinKind::Inner);
    let scoped = Fact::inclusion("orders", ["customer_id"])
        .child_filter(Predicate::eq(col("status"), lit("open")))
        .references("customers", ["id"])
        .build()
        .unwrap();
    let nn = Fact::not_null("orders", "customer_id")
        .filter(Predicate::eq(col("status"), lit("open")))
        .build()
        .unwrap();
    let g = graph_with([scoped.clone(), nn]);
    let a = analysis(&g, &step);
    let LowerBound::Scoped {
        filter, missing, ..
    } = &a.matches(Side::Left).lower
    else {
        panic!("{:?}", a.matches(Side::Left))
    };
    assert_eq!(*filter, Predicate::eq(col("status"), lit("open")));
    assert_eq!(missing.kind, MissingKind::RowCondition);
    // Scoped coverage does not say the join keeps every row, and says why.
    let f = a.preserves_rows(Side::Left);
    assert!(!f.holds);
    assert_eq!(f.missing.unwrap().kind, MissingKind::RowCondition);
    assert_eq!(a.cardinality(Side::Left), Cardinality::Unknown);

    // Known for every row: whole coverage.
    let rc = Fact::row_predicate("orders", Predicate::eq(col("status"), lit("open")))
        .build()
        .unwrap();
    let nn_open = Fact::not_null("orders", "customer_id")
        .filter(Predicate::eq(col("status"), lit("open")))
        .build()
        .unwrap();
    let g = graph_with([scoped, rc, nn_open]);
    let a = analysis(&g, &step);
    assert!(matches!(
        a.matches(Side::Left).lower,
        LowerBound::AtLeastOne { .. }
    ));
}

#[test]
fn a_condition_over_the_covered_input_limits_coverage() {
    let step = orders_customers(JoinKind::Inner)
        .with_left_condition(Predicate::eq(col("status"), lit("open")));
    let g = graph_with([
        fk("orders", &["customer_id"], "customers", &["id"]),
        not_null("orders", "customer_id"),
    ]);
    let a = analysis(&g, &step);
    // Orders that are not open never match.
    assert!(matches!(
        a.matches(Side::Left).lower,
        LowerBound::Scoped { .. }
    ));
    assert!(!a.preserves_rows(Side::Left).holds);
}

#[test]
fn an_unmodeled_residual_defeats_coverage_but_not_uniqueness() {
    let step = orders_customers(JoinKind::Inner).with_residual("o.amount < c.limit");
    let g = graph_with([
        fk("orders", &["customer_id"], "customers", &["id"]),
        not_null("orders", "customer_id"),
        unique("customers", &["id"]),
    ]);
    let a = analysis(&g, &step);
    assert_eq!(
        lower_missing(&a, Side::Left).kind,
        MissingKind::UnmodeledCondition
    );
    assert!(matches!(
        a.matches(Side::Left).upper,
        UpperBound::AtMostOne { .. }
    ));
    assert_eq!(a.cardinality(Side::Left), Cardinality::ZeroOrOne);
}

#[test]
fn a_shared_spine_does_not_cover_either_input() {
    // orders and customers both sit inside a spine; neither covers the other.
    let step = orders_customers(JoinKind::Inner);
    let g = graph_with([
        fk("orders", &["customer_id"], "spine", &["id"]),
        fk("customers", &["id"], "spine", &["id"]),
        not_null("orders", "customer_id"),
        unique("spine", &["id"]),
    ]);
    let a = analysis(&g, &step);
    assert_eq!(lower_missing(&a, Side::Left).kind, MissingKind::Inclusion);
    assert_eq!(lower_missing(&a, Side::Right).kind, MissingKind::Inclusion);
}

#[test]
fn mutual_inclusion_is_not_uniqueness() {
    let step = orders_customers(JoinKind::Inner);
    let g = graph_with([
        fk("orders", &["customer_id"], "customers", &["id"]),
        fk("customers", &["id"], "orders", &["customer_id"]),
        not_null("orders", "customer_id"),
        not_null("customers", "id"),
    ]);
    let a = analysis(&g, &step);
    assert_eq!(a.cardinality(Side::Left), Cardinality::OneOrMore);
    assert_eq!(a.cardinality(Side::Right), Cardinality::OneOrMore);
    assert!(!a.avoids_fanout(Side::Left).holds);
    assert!(!a.avoids_fanout(Side::Right).holds);
    assert_eq!(
        a.avoids_fanout(Side::Left).missing.unwrap().kind,
        MissingKind::Unique
    );
}

#[test]
fn uniqueness_must_be_on_the_join_key_within_the_admitted_rows() {
    let step =
        orders_customers(JoinKind::Left).with_right_condition(Predicate::eq(col("active"), lit(1)));
    // Unique among active customers only: matches the condition the join imposes.
    let scoped = Fact::unique("customers")
        .columns(["id"])
        .filter(Predicate::eq(col("active"), lit(1)))
        .build()
        .unwrap();
    let a = analysis(&graph_with([scoped.clone()]), &step);
    assert!(a.avoids_fanout(Side::Left).holds);

    // Unique among inactive customers only: the join admits active ones.
    let wrong = Fact::unique("customers")
        .columns(["id"])
        .filter(Predicate::eq(col("active"), lit(0)))
        .build()
        .unwrap();
    let a = analysis(&graph_with([wrong]), &step);
    let f = a.avoids_fanout(Side::Left);
    assert!(!f.holds);
    assert_eq!(f.missing.unwrap().kind, MissingKind::UniqueScope);

    // A key that is only part of the join key does not bound matches on the whole key... it
    // does: a subset of the equated columns is enough; a column outside them is not.
    let composite = JoinStep::new("j2", JoinKind::Inner, "orders", "customers")
        .on("customer_id", "id")
        .left_column("o_id", "id");
    let on_name = unique("customers", &["name"]);
    let a = analysis(&graph_with([on_name]), &composite);
    assert!(!a.avoids_fanout(Side::Left).holds);
    let on_id = unique("customers", &["id"]);
    let a = analysis(&graph_with([on_id]), &composite);
    assert!(a.avoids_fanout(Side::Left).holds);
}

// ---------------------------------------------------------------------------------- grain

#[test]
fn a_left_join_keeps_the_left_grain_only_with_a_unique_right_key() {
    let step = orders_customers(JoinKind::Left);
    let key = unique("orders", &["id"]);

    // Unique customers: the left key survives and the derivation names both premises.
    let uq = unique("customers", &["id"]);
    let mut g = graph_with([key.clone(), uq.clone()]);
    let report = run(&mut g, step.clone());
    let out_key = unique("j", &["o_id"]);
    assert!(holds(&g, &out_key), "{report:#?}");
    let d = g.derivations(&out_key.id());
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].rule, "join/grain_preserved");
    let mut premises = d[0].premises.clone();
    premises.sort();
    let mut expected = vec![key.id(), uq.id()];
    expected.sort();
    assert_eq!(premises, expected);
    // Disabling the customers key loses the proof.
    let lost = g.lost_without(&[uq.id()]).unwrap();
    assert!(lost.contains(&out_key.id()));

    // Not unique: the left row can be duplicated, and the first missing premise says so.
    let mut g = graph_with([key.clone()]);
    let report = run(&mut g, step.clone());
    assert!(!known(&g, &unique("j", &["o_id"])));
    assert!(dropped_reasons(&report).contains(&DropReason::JoinFanout));
    let a = analysis(&g, &step);
    let f = a.preserves_grain(Side::Left);
    assert!(!f.holds);
    assert_eq!(f.missing.as_ref().unwrap().kind, MissingKind::Unique);
    assert_eq!(
        f.missing.unwrap().fact.as_deref(),
        Some(
            &Fact::unique("customers")
                .columns(["id"])
                .matching(Matching::Sql)
                .build()
                .unwrap()
        )
    );
    // Under fanout the output grain is the pair key.
    let mut g = graph_with([key, unique("customers", &["id"])]);
    let _ = run(&mut g, orders_customers(JoinKind::Left));
    // (customers is unique above, so this checks the pair key still appears alongside)
    assert!(holds(&g, &unique("j", &["c_id", "o_id"])));
}

#[test]
fn fanout_leaves_a_composite_grain() {
    let step = orders_customers(JoinKind::Inner);
    // Neither side bounds the other, but a key on each makes `(o.id, c.id)` a key.
    let mut g = graph_with([unique("orders", &["id"]), unique("customers", &["id"])]);
    // Remove the bound: join on a column that is not the customers key.
    let step2 = JoinStep::new("j", JoinKind::Inner, "orders", "customers")
        .on("customer_id", "name")
        .left_column("o_id", "id")
        .right_column("c_id", "id")
        .right_column("c_name", "name");
    let _ = run(&mut g, step2);
    assert!(!known(&g, &unique("j", &["o_id"])));
    assert!(holds(&g, &unique("j", &["c_id", "o_id"])));
    let a = analysis(&g, &step);
    assert!(a.preserves_grain(Side::Left).holds);
}

#[test]
fn the_right_key_of_a_left_join_is_unique_only_over_matched_rows() {
    // orders unique on customer_id too (one order per customer): customers key survives, but
    // unmatched customers... a LEFT join keeps no unmatched customers; orders without a
    // customer produce null-extended rows whose `c_id` is NULL.
    let step = orders_customers(JoinKind::Left);
    let mut g = graph_with([
        unique("customers", &["id"]),
        unique("orders", &["customer_id"]),
    ]);
    let _ = run(&mut g, step);
    // SQL-matching uniqueness over every row...
    let sql = Fact::unique("j")
        .columns(["c_id"])
        .matching(Matching::Sql)
        .build()
        .unwrap();
    assert!(holds(&g, &sql));
    // ...and null-safe uniqueness only where the row is matched.
    let matched = Fact::unique("j")
        .columns(["c_id"])
        .matching(Matching::NullSafe)
        .filter(Predicate::is_not_null(col("c_id")))
        .build()
        .unwrap();
    assert!(holds(&g, &matched));
    let unscoped_null_safe = Fact::unique("j").columns(["c_id"]).build().unwrap();
    assert!(!known(&g, &unscoped_null_safe));
}

// ---------------------------------------------------------------------------------- null extension

#[test]
fn right_facts_of_a_left_join_are_guarded_unless_coverage_collapses_it() {
    let step = orders_customers(JoinKind::Left);
    let rc = Fact::row_predicate("customers", Predicate::gt(col("id"), lit(0)))
        .build()
        .unwrap();
    let nn_name = not_null("customers", "name");

    // No coverage: `c_id IS NOT NULL => c_id > 0`.
    let mut g = graph_with([rc.clone(), nn_name.clone()]);
    let report = run(&mut g, step.clone());
    let guarded = Fact::row_predicate(
        "j",
        Predicate::any([
            Predicate::is_null(col("c_id")),
            Predicate::gt(col("c_id"), lit(0)),
        ]),
    )
    .build()
    .unwrap();
    assert!(holds(&g, &guarded), "{report:#?}");
    let guarded_nn = Fact::row_predicate(
        "j",
        Predicate::any([
            Predicate::is_null(col("c_id")),
            Predicate::is_not_null(col("c_name")),
        ]),
    )
    .build()
    .unwrap();
    assert!(holds(&g, &guarded_nn));
    assert!(!known(&g, &not_null("j", "c_name")));
    let d = g.derivations(&guarded.id());
    assert_eq!(d[0].rule, "join/row_predicate_guarded");

    // Coverage (inclusion + non-null child) collapses the join to an inner join: the facts flow
    // unguarded, and their proofs depend on the coverage premises.
    let inc = fk("orders", &["customer_id"], "customers", &["id"]);
    let nn = not_null("orders", "customer_id");
    let mut g = graph_with([rc, nn_name, inc.clone(), nn]);
    let _ = run(&mut g, step);
    assert!(holds(&g, &not_null("j", "c_name")));
    let unguarded = Fact::row_predicate("j", Predicate::gt(col("c_id"), lit(0)))
        .build()
        .unwrap();
    assert!(holds(&g, &unguarded));
    let lost = g.lost_without(&[inc.id()]).unwrap();
    assert!(lost.contains(&not_null("j", "c_name").id()));
    assert!(lost.contains(&unguarded.id()));
}

#[test]
fn a_scope_that_excludes_the_null_row_needs_no_guard() {
    let step = orders_customers(JoinKind::Left);
    // `id > 0` is not TRUE on an all-NULL row, so null-extended rows are out of scope.
    let scoped = Fact::not_null("customers", "name")
        .filter(Predicate::gt(col("id"), lit(0)))
        .build()
        .unwrap();
    let mut g = graph_with([scoped]);
    let _ = run(&mut g, step);
    let expected = Fact::not_null("j", "c_name")
        .filter(Predicate::gt(col("c_id"), lit(0)))
        .build()
        .unwrap();
    assert!(holds(&g, &expected));
}

#[test]
fn a_guard_needs_a_visible_join_column() {
    // The customers key is not selected: nothing tells matched rows from null-extended ones.
    let step = JoinStep::new("j", JoinKind::Left, "orders", "customers")
        .on("customer_id", "id")
        .left_column("o_id", "id")
        .right_column("c_name", "name");
    let mut g = graph_with([not_null("customers", "name")]);
    let report = run(&mut g, step);
    assert!(dropped_reasons(&report).contains(&DropReason::JoinNullExtension));
    assert!(!known(&g, &not_null("j", "c_name")));
}

#[test]
fn equality_and_conditions_hold_in_matched_rows_only() {
    let step = orders_customers(JoinKind::Left)
        .with_right_condition(Predicate::eq(col("active"), lit(1)))
        .with_left_condition(Predicate::eq(col("status"), lit("open")));
    let mut g = graph_with([unique("customers", &["id"])]);
    let _ = run(&mut g, step);
    let eq = Fact::row_predicate(
        "j",
        Predicate::any([
            Predicate::is_null(col("c_id")),
            Predicate::eq(col("o_customer_id"), col("c_id")),
        ]),
    )
    .build()
    .unwrap();
    assert!(holds(&g, &eq));
    // The right condition holds where the row is matched; the left condition too (unmatched
    // left rows have a NULL right key).
    let active = Fact::row_predicate(
        "j",
        Predicate::any([
            Predicate::is_null(col("c_id")),
            Predicate::eq(col("c_active"), lit(1)),
        ]),
    )
    .build()
    .unwrap();
    assert!(holds(&g, &active));
    // An unguarded left condition would be wrong: left rows with another status are kept.
    let wrong = Fact::row_predicate("j", Predicate::eq(col("o_status"), lit("open")))
        .build()
        .unwrap();
    assert!(!known(&g, &wrong));
}

#[test]
fn an_inner_join_states_its_condition_unguarded() {
    let step = orders_customers(JoinKind::Inner)
        .with_right_condition(Predicate::eq(col("active"), lit(1)));
    let mut g = graph_with([]);
    let _ = run(&mut g, step);
    assert!(holds(
        &g,
        &Fact::row_predicate("j", Predicate::eq(col("c_active"), lit(1)))
            .build()
            .unwrap()
    ));
    assert!(holds(&g, &not_null("j", "o_customer_id")));
    assert!(holds(&g, &not_null("j", "c_id")));
    assert!(holds(
        &g,
        &Fact::row_predicate("j", Predicate::eq(col("o_customer_id"), col("c_id")))
            .build()
            .unwrap()
    ));
    // Every output key tuple occurs among the admitted customers.
    let matched = Fact::inclusion("j", ["o_customer_id"])
        .references("customers", ["id"])
        .parent_filter(Predicate::eq(col("active"), lit(1)))
        .build()
        .unwrap();
    assert!(holds(&g, &matched));
}

// ---------------------------------------------------------------------------------- inclusions

#[test]
fn inclusions_follow_the_side_that_moves() {
    let step = orders_customers(JoinKind::Inner);
    // refunds.order_id ⊆ orders.id: a parent inclusion into orders. Inner join may drop orders
    // without a customer, so it cannot be carried to the output...
    let into_orders = fk("refunds", &["order_id"], "orders", &["id"]);
    let mut g = graph_with([into_orders.clone()]);
    let report = run(&mut g, step.clone());
    assert!(dropped_reasons(&report).contains(&DropReason::JoinMayDropRows));
    // ...unless every order is guaranteed a match.
    let mut g = graph_with([
        into_orders,
        fk("orders", &["customer_id"], "customers", &["id"]),
        not_null("orders", "customer_id"),
    ]);
    let _ = run(&mut g, step.clone());
    let carried = fk("refunds", &["order_id"], "j", &["o_id"]);
    assert!(holds(&g, &carried));

    // The child side moves regardless of drops: orders.customer_id ⊆ regions.id.
    let child = fk("orders", &["customer_id"], "regions", &["id"]);
    let mut g = graph_with([child]);
    let _ = run(&mut g, step);
    assert!(holds(&g, &fk("j", &["o_customer_id"], "regions", &["id"])));
}

#[test]
fn fanout_weakens_bag_containment_to_set_containment() {
    let step = orders_customers(JoinKind::Inner);
    let bag = Fact::inclusion("orders", ["customer_id"])
        .references("regions", ["id"])
        .bag()
        .build()
        .unwrap();
    // customers not unique: an order can be repeated, so the bag claim weakens.
    let mut g = graph_with([bag.clone()]);
    let _ = run(&mut g, step.clone());
    let as_set = fk("j", &["o_customer_id"], "regions", &["id"]);
    assert!(holds(&g, &as_set));
    let still_bag = Fact::inclusion("j", ["o_customer_id"])
        .references("regions", ["id"])
        .bag()
        .build()
        .unwrap();
    assert!(!known(&g, &still_bag));
    // unique customers: no fanout, so the bag claim survives.
    let mut g = graph_with([bag, unique("customers", &["id"])]);
    let _ = run(&mut g, step);
    assert!(holds(&g, &still_bag));
}

#[test]
fn rows_kept_are_recorded_as_a_bag_inclusion_into_the_output() {
    let step = orders_customers(JoinKind::Inner);
    let inc = fk("orders", &["customer_id"], "customers", &["id"]);
    let nn = not_null("orders", "customer_id");
    let mut g = graph_with([inc.clone(), nn.clone()]);
    let _ = run(&mut g, step.clone());
    let kept = Fact::inclusion("orders", ["customer_id", "id", "status"])
        .references("j", ["o_customer_id", "o_id", "o_status"])
        .matching(Matching::NullSafe)
        .bag()
        .build()
        .unwrap();
    assert!(holds(&g, &kept));
    let d = g.derivations(&kept.id());
    assert_eq!(d[0].rule, "join/coverage");
    assert!(d[0].premises.contains(&inc.id()) && d[0].premises.contains(&nn.id()));
    // Without the non-null premise the inclusion into the output is gone.
    let mut g = graph_with([inc]);
    let _ = run(&mut g, step);
    assert!(!known(&g, &kept));
    // The left side of a LEFT join keeps its rows by construction: no premises.
    let mut g = graph_with([]);
    let _ = run(&mut g, orders_customers(JoinKind::Left));
    let d = g.derivations(&kept.id());
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].rule, "join/rows_preserved");
    assert!(d[0].premises.is_empty());
}

// ---------------------------------------------------------------------------------- kinds

#[test]
fn right_and_full_joins_mirror_the_left_join() {
    // RIGHT: customers is preserved, orders is null-supplying.
    let step = orders_customers(JoinKind::Right);
    let nn = not_null("orders", "status");
    let mut g = graph_with([nn, unique("orders", &["id"])]);
    let _ = run(&mut g, step.clone());
    let guarded = Fact::row_predicate(
        "j",
        Predicate::any([
            Predicate::is_null(col("o_customer_id")),
            Predicate::is_not_null(col("o_status")),
        ]),
    )
    .build()
    .unwrap();
    assert!(holds(&g, &guarded));
    let a = analysis(&g, &step);
    assert!(a.preserves_rows(Side::Right).holds);
    assert!(!a.avoids_null_extension(Side::Left).holds);
    assert!(a.avoids_null_extension(Side::Right).holds);

    // FULL: both sides null-extended unless covered; both rows kept.
    let step = orders_customers(JoinKind::Full);
    let a = analysis(&graph_with([]), &step);
    assert!(a.preserves_rows(Side::Left).holds && a.preserves_rows(Side::Right).holds);
    assert!(!a.avoids_null_extension(Side::Left).holds);
    assert!(!a.avoids_null_extension(Side::Right).holds);
    // Two null-extended sides must not claim null-safe pair uniqueness.
    let mut g = graph_with([unique("orders", &["id"]), unique("customers", &["id"])]);
    let _ = run(&mut g, step);
    assert!(holds(
        &g,
        &Fact::unique("j")
            .columns(["c_id", "o_id"])
            .matching(Matching::Sql)
            .build()
            .unwrap()
    ));
    assert!(!known(&g, &unique("j", &["c_id", "o_id"])));
}

#[test]
fn a_full_join_with_coverage_on_one_side_still_extends_the_other() {
    let step = orders_customers(JoinKind::Full);
    let g = graph_with([
        fk("orders", &["customer_id"], "customers", &["id"]),
        not_null("orders", "customer_id"),
    ]);
    let a = analysis(&g, &step);
    // Every order has a customer: no order is unmatched, so customers are never null-extended...
    assert!(a.avoids_null_extension(Side::Right).holds);
    // ...but customers without orders still produce rows with NULL order columns.
    assert!(!a.avoids_null_extension(Side::Left).holds);
}

#[test]
fn cross_joins_keep_row_facts_but_not_keys_or_rows() {
    let step = JoinStep::new("j", JoinKind::Cross, "orders", "config")
        .left_column("o_id", "id")
        .right_column("c_v", "v");
    let mut g = graph_with([
        unique("orders", &["id"]),
        not_null("orders", "id"),
        not_null("config", "v"),
    ]);
    let report = run(&mut g, step.clone());
    assert!(holds(&g, &not_null("j", "o_id")));
    assert!(holds(&g, &not_null("j", "c_v")));
    assert!(!known(&g, &unique("j", &["o_id"])));
    assert!(dropped_reasons(&report).contains(&DropReason::JoinFanout));
    // A key on each side still gives the pair key.
    let mut g = graph_with([unique("orders", &["id"]), unique("config", &["v"])]);
    let _ = run(&mut g, step.clone());
    assert!(holds(&g, &unique("j", &["c_v", "o_id"])));
    let a = analysis(&g, &step);
    let f = a.preserves_rows(Side::Left);
    assert!(!f.holds);
    assert_eq!(f.missing.unwrap().kind, MissingKind::MayBeEmpty);
}

#[test]
fn semi_joins_keep_each_left_row_once_and_anti_joins_keep_only_unmatched_rows() {
    let semi = JoinStep::new("j", JoinKind::Semi, "orders", "customers")
        .on("customer_id", "id")
        .left_column("o_id", "id")
        .left_column("o_customer_id", "customer_id")
        .with_right_condition(Predicate::eq(col("active"), lit(1)));
    let mut g = graph_with([
        unique("orders", &["id"]),
        not_null("orders", "status"),
        unique("customers", &["name"]),
    ]);
    let report = run(&mut g, semi.clone());
    // No fanout even though customers is not unique on the join key.
    assert!(holds(&g, &unique("j", &["o_id"])));
    assert!(holds(&g, &not_null("j", "o_customer_id")));
    // Right columns do not exist in the output.
    assert!(dropped_reasons(&report).contains(&DropReason::JoinInputAbsent));
    // The matched left keys occur among the admitted customers.
    let matched = Fact::inclusion("j", ["o_customer_id"])
        .references("customers", ["id"])
        .parent_filter(Predicate::eq(col("active"), lit(1)))
        .build()
        .unwrap();
    assert!(holds(&g, &matched));
    let a = analysis(&g, &semi);
    assert!(a.avoids_fanout(Side::Left).holds);
    assert!(!a.preserves_rows(Side::Left).holds);
    assert!(!a.preserves_rows(Side::Right).holds);

    // With coverage a semi join keeps every left row.
    let covered = graph_with([
        fk_into(
            "orders",
            &["customer_id"],
            "customers",
            &["id"],
            Predicate::eq(col("active"), lit(1)),
        ),
        not_null("orders", "customer_id"),
    ]);
    let a = analysis(&covered, &semi);
    assert!(a.preserves_rows(Side::Left).holds);

    // Anti join: a sub-bag of the left rows; inclusions into the left side do not survive.
    let anti = JoinStep::new("j", JoinKind::Anti, "orders", "customers")
        .on("customer_id", "id")
        .left_column("o_id", "id");
    let mut g = graph_with([
        unique("orders", &["id"]),
        fk("refunds", &["order_id"], "orders", &["id"]),
    ]);
    let report = run(&mut g, anti.clone());
    assert!(holds(&g, &unique("j", &["o_id"])));
    assert!(dropped_reasons(&report).contains(&DropReason::JoinMayDropRows));
    // Even full coverage never makes an anti join keep rows, and it records no row inclusion.
    let a = analysis(&covered, &anti);
    assert!(!a.preserves_rows(Side::Left).holds);
    let mut g = covered.clone();
    let _ = run(&mut g, anti);
    assert!(!g.ids().any(|id| {
        matches!(g.fact(id), Some(Fact::Inclusion(i)) if i.parent.relation.as_str() == "j")
    }));
}

// ---------------------------------------------------------------------------------- explanations

#[test]
fn explanations_name_the_premises_and_the_missing_one() {
    let step = orders_customers(JoinKind::Inner);
    let g = graph_with([
        fk("orders", &["customer_id"], "customers", &["id"]),
        unique("customers", &["id"]),
    ]);
    let text = analysis(&g, &step).explain();
    assert!(text.contains("inner join `j`"));
    assert!(text.contains("not_null"));
    assert!(text.contains("zero_or_one"));
    // Deterministic.
    assert_eq!(text, analysis(&g, &step).explain());

    // The conclusion's explanation through the graph lists the exact premises in order.
    let mut g = graph_with([
        unique("orders", &["id"]),
        unique("customers", &["id"]),
        fk("orders", &["customer_id"], "customers", &["id"]),
        not_null("orders", "customer_id"),
    ]);
    let _ = run(&mut g, step);
    let key = unique("j", &["o_id"]);
    let explanation = g.explain(&key.id()).unwrap().render();
    assert!(explanation.contains("join/grain_preserved"));
    assert!(explanation.contains("orders"));
    assert!(explanation.contains("customers"));
}

#[test]
fn output_keys_are_the_unique_facts_the_rule_derives() {
    let step = orders_customers(JoinKind::Left);
    let g = graph_with([unique("orders", &["id"]), unique("customers", &["id"])]);
    let a = analysis(&g, &step);
    let keys = a.output_keys();
    assert!(keys
        .iter()
        .any(|k| k.columns == vec![Column::new("o_id")] && k.rule == "join/grain_preserved"));
    assert!(keys.iter().any(|k| k.rule == "join/pair_key_unique"));
    // Everything it reports is what the graph records.
    let mut g2 = g.clone();
    let _ = run(&mut g2, step);
    for k in keys {
        let fact = Fact::Unique(UniqueFact {
            scope: k.scope,
            columns: k.columns,
            matching: k.matching,
        });
        assert!(known(&g2, &fact));
    }
}

#[test]
fn repeated_runs_are_idempotent_and_serializable() {
    let step = orders_customers(JoinKind::Left);
    let mut g = graph_with([
        unique("orders", &["id"]),
        unique("customers", &["id"]),
        fk("orders", &["customer_id"], "customers", &["id"]),
        not_null("orders", "customer_id"),
    ]);
    let _ = run(&mut g, step.clone());
    let n = g.len();
    let _ = run(&mut g, step.clone());
    assert_eq!(n, g.len());
    // The step and the analysis results are plain data.
    let json = serde_json::to_string(&Step::from(step.clone())).unwrap();
    let back: Step = serde_json::from_str(&json).unwrap();
    assert_eq!(back, Step::from(step.clone()));
    let a = analysis(&g, &step);
    let f = a.preserves_rows(Side::Left);
    let json = serde_json::to_string(&f).unwrap();
    let back: Finding = serde_json::from_str(&json).unwrap();
    assert_eq!(back, f);
    // An older step document without side conditions still loads.
    let mut v: serde_json::Value = serde_json::to_value(Step::from(step)).unwrap();
    v.as_object_mut().unwrap().remove("left_condition");
    v.as_object_mut().unwrap().remove("right_condition");
    let _: Step = serde_json::from_value(v).unwrap();
}
