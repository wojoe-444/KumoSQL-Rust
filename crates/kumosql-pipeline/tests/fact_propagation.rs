//! The pipeline bridge of fact propagation: queries become steps, facts flow (or stop) with reasons.

use indexmap::IndexMap;
use kumosql_facts::propagation::{DropReason, Propagator};
use kumosql_facts::{Fact, FactGraph};
use kumosql_pipeline::fact_propagation::{plan_pipeline, propagate_pipeline};
use kumosql_pipeline::{Pipeline, SourceSchema};

fn schema(tables: &[(&str, &[&str])]) -> SourceSchema {
    let mut s = SourceSchema::new();
    for (t, cols) in tables {
        s.insert(
            (*t).to_string(),
            cols.iter()
                .map(|c| ((*c).to_string(), "INT64".to_string()))
                .collect::<IndexMap<_, _>>(),
        );
    }
    s
}

fn unique(rel: &str, cols: &[&str]) -> Fact {
    Fact::unique(rel)
        .columns(cols.iter().copied())
        .build()
        .unwrap()
}

fn not_null(rel: &str, c: &str) -> Fact {
    Fact::not_null(rel, c).build().unwrap()
}

fn run(
    queries: &[(&str, &str)],
    tables: &[(&str, &[&str])],
    facts: Vec<Fact>,
) -> (
    FactGraph,
    kumosql_facts::propagation::PropagationReport,
    Pipeline,
) {
    let p = Pipeline::from_queries(queries.iter().copied(), Some(schema(tables)));
    let mut g = FactGraph::new();
    for f in facts {
        g.assume(f).unwrap();
    }
    let (_, report) = propagate_pipeline(&p, &mut g, &Propagator::new());
    (g, report, p)
}

fn holds(g: &FactGraph, f: &Fact) -> bool {
    g.supported().contains(&f.id())
}

fn reasons(r: &kumosql_facts::propagation::PropagationReport) -> Vec<DropReason> {
    r.dropped().map(|d| d.reason).collect()
}

#[test]
fn multi_hop_aliases_carry_keys_through_models() {
    let (g, report, _) = run(
        &[
            (
                "stg.orders",
                "SELECT id AS order_id, customer_id FROM raw.orders",
            ),
            (
                "int.orders",
                "SELECT order_id AS oid, customer_id AS cust FROM stg.orders",
            ),
            ("mart.orders", "SELECT oid AS k FROM int.orders"),
        ],
        &[("raw.orders", &["id", "customer_id"])],
        vec![unique("raw.orders", &["id"]), not_null("raw.orders", "id")],
    );
    assert!(holds(&g, &unique("mart.orders", &["k"])), "{report:#?}");
    assert!(holds(&g, &not_null("mart.orders", "k")));
    // the hop-by-hop path is recorded as derivations
    let exp = g.explain(&unique("mart.orders", &["k"]).id()).unwrap();
    assert!(format!("{exp:?}").contains("raw.orders"));
}

#[test]
fn a_hidden_determinant_stops_the_key_with_a_reason() {
    // `id` is the key but is not selected: the projected rows may repeat.
    let (g, report, _) = run(
        &[("stg.t", "SELECT customer_id FROM raw.orders")],
        &[("raw.orders", &["id", "customer_id"])],
        vec![unique("raw.orders", &["id"])],
    );
    assert!(!holds(&g, &unique("stg.t", &["customer_id"])));
    assert!(
        reasons(&report).contains(&DropReason::HiddenColumn),
        "{:?}",
        reasons(&report)
    );
}

#[test]
fn opaque_expressions_drop_facts_about_their_inputs() {
    let (g, report, _) = run(
        &[(
            "stg.t",
            "SELECT CAST(id AS STRING) AS id, customer_id FROM raw.orders",
        )],
        &[("raw.orders", &["id", "customer_id"])],
        vec![
            unique("raw.orders", &["id"]),
            not_null("raw.orders", "customer_id"),
        ],
    );
    assert!(!holds(&g, &unique("stg.t", &["id"])));
    assert!(reasons(&report).contains(&DropReason::OpaqueExpression));
    // the untouched column keeps its fact
    assert!(holds(&g, &not_null("stg.t", "customer_id")));
}

#[test]
fn where_keeps_keys_and_strengthens_nullability() {
    let (g, _, _) = run(
        &[(
            "stg.t",
            "SELECT id, region FROM raw.t WHERE region = 'eu' AND id IS NOT NULL",
        )],
        &[("raw.t", &["id", "region"])],
        vec![unique("raw.t", &["id"])],
    );
    assert!(holds(&g, &unique("stg.t", &["id"])));
    assert!(holds(&g, &not_null("stg.t", "id")));
    assert!(
        holds(&g, &not_null("stg.t", "region")),
        "region = 'eu' rejects NULL"
    );
}

#[test]
fn filtering_the_parent_side_of_an_inclusion_drops_it_but_the_child_side_keeps_it() {
    let fk = Fact::inclusion("raw.orders", ["customer_id"])
        .references("raw.customers", ["id"])
        .build()
        .unwrap();
    // child filtered: inclusion survives
    let (g, _, _) = run(
        &[
            (
                "stg.orders",
                "SELECT customer_id FROM raw.orders WHERE amount > 0",
            ),
            ("stg.customers", "SELECT id FROM raw.customers"),
        ],
        &[
            ("raw.orders", &["customer_id", "amount"]),
            ("raw.customers", &["id"]),
        ],
        vec![fk.clone()],
    );
    let kept = Fact::inclusion("stg.orders", ["customer_id"])
        .references("stg.customers", ["id"])
        .build()
        .unwrap();
    assert!(holds(&g, &kept));
    // parent filtered: inclusion must not survive
    let (g, report, _) = run(
        &[
            ("stg.orders", "SELECT customer_id FROM raw.orders"),
            ("stg.customers", "SELECT id FROM raw.customers WHERE active"),
        ],
        &[
            ("raw.orders", &["customer_id"]),
            ("raw.customers", &["id", "active"]),
        ],
        vec![fk],
    );
    assert!(!holds(&g, &kept));
    assert!(reasons(&report).contains(&DropReason::ParentFilterMayDestroyInclusion));
}

#[test]
fn group_by_derives_key_uniqueness_and_drops_aggregate_facts() {
    let (g, _, _) = run(
        &[(
            "agg.t",
            "SELECT region, COUNT(*) AS n FROM raw.t GROUP BY region",
        )],
        &[("raw.t", &["region", "x"])],
        vec![not_null("raw.t", "region"), not_null("raw.t", "x")],
    );
    assert!(holds(&g, &unique("agg.t", &["region"])));
    assert!(holds(&g, &not_null("agg.t", "region")));
    assert!(!holds(&g, &not_null("agg.t", "n")));
}

#[test]
fn union_all_needs_disjoint_branches_for_uniqueness() {
    let tables: &[(&str, &[&str])] = &[("raw.a", &["id", "kind"]), ("raw.b", &["id", "kind"])];
    let facts = vec![unique("raw.a", &["id"]), unique("raw.b", &["id"])];
    let (g, report, _) = run(
        &[("u.t", "SELECT id FROM raw.a UNION ALL SELECT id FROM raw.b")],
        tables,
        facts.clone(),
    );
    assert!(!holds(&g, &unique("u.t", &["id"])));
    assert!(reasons(&report).contains(&DropReason::BranchesNotDisjoint));
    let (g, _, _) = run(
        &[(
            "u.t",
            "SELECT id FROM raw.a WHERE id < 100 UNION ALL SELECT id FROM raw.b WHERE id >= 100",
        )],
        tables,
        facts,
    );
    assert!(holds(&g, &unique("u.t", &["id"])));
}

#[test]
fn union_distinct_is_unique_over_all_columns() {
    let (g, _, _) = run(
        &[(
            "u.t",
            "SELECT id, kind FROM raw.a UNION DISTINCT SELECT id, kind FROM raw.b",
        )],
        &[("raw.a", &["id", "kind"]), ("raw.b", &["id", "kind"])],
        vec![],
    );
    assert!(holds(&g, &unique("u.t", &["id", "kind"])));
}

#[test]
fn a_join_keeps_the_left_key_only_when_the_right_side_is_unique_on_the_join_key() {
    let tables: &[(&str, &[&str])] = &[
        ("raw.orders", &["id", "customer_id"]),
        ("raw.customers", &["id", "name"]),
    ];
    let query = [(
        "j.t",
        "SELECT o.id, c.name FROM raw.orders o JOIN raw.customers c ON o.customer_id = c.id",
    )];
    // Customers are not known to be unique: an order can match several, so its key repeats.
    let (g, report, _) = run(&query, tables, vec![unique("raw.orders", &["id"])]);
    assert!(!holds(&g, &unique("j.t", &["id"])));
    assert!(reasons(&report).contains(&DropReason::JoinFanout));
    // With a unique customer key the order grain survives.
    let (g, _, _) = run(
        &query,
        tables,
        vec![
            unique("raw.orders", &["id"]),
            unique("raw.customers", &["id"]),
        ],
    );
    assert!(holds(&g, &unique("j.t", &["id"])));
}

#[test]
fn incremental_models_are_a_boundary() {
    let mut p = Pipeline::from_queries(
        [
            ("stg.t", "SELECT id FROM raw.t"),
            ("mart.t", "SELECT id FROM stg.t"),
        ],
        Some(schema(&[("raw.t", &["id"])])),
    );
    p.models.get_mut("stg.t").unwrap().kind = kumosql_pipeline::ModelKind::Incremental;
    let mut g = FactGraph::new();
    g.assume(unique("raw.t", &["id"])).unwrap();
    let (_, report) = propagate_pipeline(&p, &mut g, &Propagator::new());
    assert!(!holds(&g, &unique("stg.t", &["id"])));
    assert!(!holds(&g, &unique("mart.t", &["id"])));
    assert!(reasons(&report).contains(&DropReason::IncrementalBoundary));
}

#[test]
fn cycles_are_skipped_without_losing_the_rest() {
    let (g, report, p) = run(
        &[
            ("a.t", "SELECT id FROM b.t"),
            ("b.t", "SELECT id FROM a.t"),
            ("ok.t", "SELECT id FROM raw.t"),
        ],
        &[("raw.t", &["id"])],
        vec![unique("raw.t", &["id"])],
    );
    assert!(!p.cyclic_models().is_empty());
    assert!(!report.skipped.is_empty());
    assert!(holds(&g, &unique("ok.t", &["id"])));
}

#[test]
fn unresolved_lineage_is_opaque() {
    // `x` does not exist in raw.t: the trace cannot resolve it, so nothing flows.
    let (g, _, p) = run(
        &[("stg.t", "SELECT id, nope FROM raw.t")],
        &[("raw.t", &["id"])],
        vec![unique("raw.t", &["id"])],
    );
    let plan = plan_pipeline(&p);
    assert!(plan.notes.contains_key("stg.t"));
    assert!(!holds(&g, &unique("stg.t", &["id"])));
}

#[test]
fn replay_uses_the_current_pipeline_plan() {
    use kumosql_facts::{AdmissionContext, Evidence, EvidenceTable, SelectionPolicy};

    let key = unique("raw.t", &["id"]);
    let (graph, trace, pipeline) = run(
        &[("stg.t", "SELECT id AS k FROM raw.t WHERE id > 0")],
        &[("raw.t", &["id"])],
        vec![key.clone()],
    );
    let mut evidence = EvidenceTable::new();
    evidence.attach_to(&key, Evidence::declared("key")).unwrap();
    let replay = |pipeline: &Pipeline| {
        trace.admit_with_plan(
            &plan_pipeline(pipeline).plan,
            &graph,
            &evidence,
            SelectionPolicy::contractual(),
            &AdmissionContext::new(),
        )
    };
    let current = replay(&pipeline);
    let output = unique("stg.t", &["k"]).id();
    assert!(current.admitted().contains(&output));
    assert_eq!(current.conditions(&output), current.conditions(&key.id()));
    assert!(current.authorizes(&not_null("stg.t", "k").id()));

    let changed = Pipeline::from_queries(
        [("stg.t", "SELECT id AS k FROM raw.t WHERE id IS NULL")],
        Some(schema(&[("raw.t", &["id"])])),
    );
    let stale = replay(&changed);
    assert!(!stale.admitted().contains(&output));
    assert!(!stale.authorizes(&not_null("stg.t", "k").id()));
}
