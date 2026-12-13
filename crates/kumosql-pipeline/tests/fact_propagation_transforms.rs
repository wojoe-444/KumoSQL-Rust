//! Keys, non-null columns and dependencies across proven value transformations (#419).
//!
//! Every test goes through the public path: `Pipeline::from_queries` with a declared source
//! schema, `propagate_pipeline`, then the graph, the report and the plan.

use indexmap::IndexMap;
use kumosql_facts::propagation::{
    ColumnSource, DropReason, PropagationReport, Propagator, Step, TransferGuarantee,
};
use kumosql_facts::{col, lit, Fact, FactGraph, Matching, Predicate};
use kumosql_pipeline::fact_propagation::{plan_pipeline, propagate_pipeline};
use kumosql_pipeline::{Pipeline, SourceSchema};

type Tables<'a> = &'a [(&'a str, &'a [(&'a str, &'a str)])];

fn schema(tables: Tables<'_>) -> SourceSchema {
    tables
        .iter()
        .map(|(t, cols)| {
            (
                (*t).to_string(),
                cols.iter()
                    .map(|(c, ty)| ((*c).to_string(), (*ty).to_string()))
                    .collect::<IndexMap<_, _>>(),
            )
        })
        .collect()
}

fn run(
    queries: &[(&str, &str)],
    tables: Tables<'_>,
    facts: &[Fact],
) -> (FactGraph, PropagationReport, Pipeline) {
    let p = Pipeline::from_queries(queries.iter().copied(), Some(schema(tables)));
    let mut g = FactGraph::new();
    for f in facts {
        g.assume(f.clone()).unwrap();
    }
    let (_, report) = propagate_pipeline(&p, &mut g, &Propagator::new());
    (g, report, p)
}

fn unique(rel: &str, cols: &[&str]) -> Fact {
    Fact::unique(rel)
        .columns(cols.iter().copied())
        .build()
        .unwrap()
}

fn unique_sql(rel: &str, cols: &[&str]) -> Fact {
    Fact::unique(rel)
        .columns(cols.iter().copied())
        .matching(Matching::Sql)
        .build()
        .unwrap()
}

fn not_null(rel: &str, c: &str) -> Fact {
    Fact::not_null(rel, c).build().unwrap()
}

fn holds(g: &FactGraph, f: &Fact) -> bool {
    g.supported().contains(&f.id())
}

/// The drops of `fact` with their reasons and details.
fn drops_of(report: &PropagationReport, fact: &Fact) -> Vec<(DropReason, String)> {
    report
        .dropped()
        .filter(|d| d.fact == fact.id())
        .map(|d| (d.reason, d.detail.clone()))
        .collect()
}

const ORDERS: Tables<'static> = &[
    (
        "raw.orders",
        &[
            ("id", "INT64"),
            ("customer_id", "INT64"),
            ("price", "NUMERIC(10, 2)"),
            ("email", "STRING"),
            ("note", "STRING"),
            ("placed_at", "TIMESTAMP"),
        ],
    ),
    ("raw.customers", &[("id", "INT64"), ("name", "STRING")]),
];

#[test]
fn exact_widening_carries_the_key_through_aliases_and_a_downstream_consumer() {
    let key = unique("raw.orders", &["id"]);
    let sql_key = unique_sql("raw.orders", &["customer_id", "id"]);
    let (g, report, p) = run(
        &[
            (
                "stg.orders",
                "SELECT CAST(id AS NUMERIC) AS order_key, customer_id FROM raw.orders",
            ),
            (
                "mart.orders",
                "SELECT order_key AS k, customer_id FROM stg.orders",
            ),
        ],
        ORDERS,
        &[key.clone(), sql_key, not_null("raw.orders", "id")],
    );
    for f in [
        unique("stg.orders", &["order_key"]),
        not_null("stg.orders", "order_key"),
        unique_sql("stg.orders", &["customer_id", "order_key"]),
        unique("mart.orders", &["k"]),
        not_null("mart.orders", "k"),
        unique_sql("mart.orders", &["customer_id", "k"]),
    ] {
        assert!(holds(&g, &f), "{f} should hold: {report:#?}");
    }

    // Evidence: the derivation names the transformed rule and leads back to the source key.
    let explanation = g.explain(&unique("mart.orders", &["k"]).id()).unwrap();
    let rendered = explanation.render();
    assert!(
        rendered.contains("project/unique_transformed"),
        "{rendered}"
    );
    assert!(rendered.contains("raw.orders"), "{rendered}");

    // The plan records the function and the theorem that justifies it.
    let plan = plan_pipeline(&p);
    let transformed = plan
        .plan
        .steps
        .iter()
        .find_map(|s| match s {
            Step::Project(p) if p.output.as_str() == "stg.orders" => {
                p.columns.iter().find_map(|b| match &b.source {
                    ColumnSource::Transformed { name, transform } => {
                        Some((name.clone(), transform.clone()))
                    }
                    _ => None,
                })
            }
            _ => None,
        })
        .expect("a transformed binding");
    assert_eq!(transformed.0.as_str(), "id");
    assert_eq!(transformed.1.function, "CAST(INT64 AS NUMERIC)");
    assert_eq!(
        transformed.1.reflects,
        TransferGuarantee::established("exact decimal widening")
    );
}

#[test]
fn widening_through_a_cte_a_join_alias_and_bignumeric() {
    let (g, report, _) = run(
        &[
            (
                "stg.cte",
                "WITH c AS (SELECT id AS i FROM raw.orders) SELECT CAST(i AS BIGNUMERIC) AS k FROM c",
            ),
            (
                "stg.joined",
                "SELECT SAFE_CAST(o.id AS NUMERIC) AS k, c.name \
                 FROM raw.orders o JOIN raw.customers c ON o.customer_id = c.id",
            ),
            (
                "stg.money",
                "SELECT id, CAST(price AS BIGNUMERIC) AS price_big FROM raw.orders",
            ),
        ],
        ORDERS,
        &[
            unique("raw.orders", &["id"]),
            unique("raw.customers", &["id"]),
            unique("raw.orders", &["price"]),
        ],
    );
    assert!(holds(&g, &unique("stg.cte", &["k"])), "{report:#?}");
    assert!(holds(&g, &unique("stg.joined", &["k"])), "{report:#?}");
    // NUMERIC(10, 2) widens exactly to BIGNUMERIC.
    assert!(
        holds(&g, &unique("stg.money", &["price_big"])),
        "{report:#?}"
    );
}

#[test]
fn a_same_type_cast_is_a_rename_and_dependencies_cross() {
    let fd = Fact::functional_dependency("raw.orders", ["id"], ["customer_id"])
        .build()
        .unwrap();
    let (g, report, _) = run(
        &[(
            "stg.t",
            "SELECT CAST(id AS NUMERIC) AS k, CAST(customer_id AS INT64) AS c FROM raw.orders",
        )],
        ORDERS,
        &[fd],
    );
    let carried = Fact::functional_dependency("stg.t", ["k"], ["c"])
        .build()
        .unwrap();
    assert!(holds(&g, &carried), "{report:#?}");
}

#[test]
fn int64_to_float64_drops_the_key_with_the_collision_but_keeps_non_null() {
    let key = unique("raw.orders", &["id"]);
    let (g, report, _) = run(
        &[(
            "stg.t",
            "SELECT CAST(id AS FLOAT64) AS id_f FROM raw.orders",
        )],
        ORDERS,
        &[key.clone(), not_null("raw.orders", "id")],
    );
    assert!(!holds(&g, &unique("stg.t", &["id_f"])));
    let drops = drops_of(&report, &key);
    assert!(
        drops.iter().any(|(r, d)| *r == DropReason::TransformedValue
            && d.contains("CAST(INT64 AS FLOAT64)")
            && d.contains("9007199254740993")),
        "{drops:?}"
    );
    // Nullability is a separate guarantee, and the cast keeps it.
    assert!(holds(&g, &not_null("stg.t", "id_f")));
}

#[test]
fn lower_round_date_and_coalesce_do_not_reflect_identity() {
    let email = unique("raw.orders", &["email"]);
    let price = unique("raw.orders", &["price"]);
    let placed = unique("raw.orders", &["placed_at"]);
    let id = unique("raw.orders", &["id"]);
    let fd = Fact::functional_dependency("raw.orders", ["id"], ["email"])
        .build()
        .unwrap();
    let (g, report, _) = run(
        &[(
            "stg.t",
            "SELECT id AS k, LOWER(email) AS email_l, ROUND(price) AS price_r, \
             DATE(placed_at) AS placed_d, COALESCE(customer_id, 0) AS cust \
             FROM raw.orders",
        )],
        ORDERS,
        &[
            email.clone(),
            price.clone(),
            placed.clone(),
            unique("raw.orders", &["customer_id"]),
            not_null("raw.orders", "customer_id"),
            id,
            fd,
        ],
    );
    for (input, output, witness) in [
        (&email, "email_l", "LOWER('A') = LOWER('a')"),
        (&price, "price_r", "1.1 and 1.2 both round to 1"),
        (&placed, "placed_d", "same date"),
    ] {
        assert!(!holds(&g, &unique("stg.t", &[output])));
        let drops = drops_of(&report, input);
        assert!(
            drops
                .iter()
                .any(|(r, d)| *r == DropReason::TransformedValue && d.contains(witness)),
            "{output}: {drops:?}"
        );
    }
    assert!(!holds(&g, &unique("stg.t", &["cust"])));
    // COALESCE maps NULL to 0: not null-faithful, so even non-null does not cross as such.
    let drops = drops_of(&report, &not_null("raw.orders", "customer_id"));
    assert!(
        drops
            .iter()
            .any(|(r, d)| *r == DropReason::TransformedValue && d.contains("NULL maps to 0")),
        "{drops:?}"
    );
    // A deterministic function still preserves equality: `id -> LOWER(email)` holds.
    let carried = Fact::functional_dependency("stg.t", ["k"], ["email_l"])
        .build()
        .unwrap();
    assert!(holds(&g, &carried), "{report:#?}");
}

#[test]
fn uncertain_types_keep_every_guarantee_unknown() {
    let key = unique("raw.orders", &["note"]);
    let (g, report, _) = run(
        &[
            // STRING to NUMERIC is not a widening.
            ("stg.a", "SELECT CAST(note AS NUMERIC) AS n FROM raw.orders"),
            // A model column has no declared type.
            ("stg.b", "SELECT id FROM raw.orders"),
            ("mart.b", "SELECT CAST(id AS NUMERIC) AS k FROM stg.b"),
            // An undeclared source table.
            ("stg.c", "SELECT CAST(x AS NUMERIC) AS k FROM raw.unknown"),
        ],
        ORDERS,
        &[
            key.clone(),
            unique("raw.orders", &["id"]),
            unique("raw.unknown", &["x"]),
        ],
    );
    assert!(!holds(&g, &unique("stg.a", &["n"])));
    assert!(drops_of(&report, &key)
        .iter()
        .any(|(r, d)| *r == DropReason::TransformedValue && d.contains("unresolved")));
    assert!(holds(&g, &unique("stg.b", &["id"])));
    assert!(!holds(&g, &unique("mart.b", &["k"])));
    assert!(drops_of(&report, &unique("stg.b", &["id"]))
        .iter()
        .any(|(r, _)| *r == DropReason::TransformedValue));
    assert!(!holds(&g, &unique("stg.c", &["k"])));
}

#[test]
fn parameterized_and_formatted_casts_stay_opaque() {
    let key = unique("raw.orders", &["id"]);
    let (g, report, _) = run(
        &[(
            "stg.t",
            "SELECT CAST(id AS NUMERIC(20, 0)) AS k FROM raw.orders",
        )],
        ORDERS,
        std::slice::from_ref(&key),
    );
    assert!(!holds(&g, &unique("stg.t", &["k"])));
    assert!(drops_of(&report, &key)
        .iter()
        .any(|(r, _)| *r == DropReason::OpaqueExpression));
}

#[test]
fn row_predicates_and_inclusions_do_not_cross_a_transformation() {
    let positive = Fact::row_predicate("raw.orders", Predicate::gt(col("id"), lit(0)))
        .build()
        .unwrap();
    let fk = Fact::inclusion("raw.orders", ["customer_id"])
        .references("raw.customers", ["id"])
        .build()
        .unwrap();
    let (g, report, _) = run(
        &[
            (
                "stg.orders",
                "SELECT CAST(id AS NUMERIC) AS id, CAST(customer_id AS NUMERIC) AS customer_id \
                 FROM raw.orders",
            ),
            ("stg.customers", "SELECT id FROM raw.customers"),
        ],
        ORDERS,
        &[positive.clone(), fk.clone()],
    );
    let kept = Fact::inclusion("stg.orders", ["customer_id"])
        .references("stg.customers", ["id"])
        .build()
        .unwrap();
    assert!(!holds(&g, &kept));
    for f in [&positive, &fk] {
        assert!(
            drops_of(&report, f)
                .iter()
                .any(|(r, _)| *r == DropReason::TransformedValue),
            "{f}: {:?}",
            drops_of(&report, f)
        );
    }
}

#[test]
fn replay_admission_does_not_vouch_for_transformed_projections() {
    use kumosql_facts::{AdmissionContext, Evidence, EvidenceTable, SelectionPolicy};

    let key = unique("raw.orders", &["id"]);
    let (graph, trace, pipeline) = run(
        &[
            ("stg.direct", "SELECT id AS k FROM raw.orders"),
            (
                "stg.cast",
                "SELECT CAST(id AS NUMERIC) AS k FROM raw.orders",
            ),
        ],
        ORDERS,
        std::slice::from_ref(&key),
    );
    let transformed = unique("stg.cast", &["k"]);
    assert!(holds(&graph, &transformed));
    let mut evidence = EvidenceTable::new();
    evidence.attach_to(&key, Evidence::declared("key")).unwrap();
    let decisions = trace.admit_with_plan(
        &plan_pipeline(&pipeline).plan,
        &graph,
        &evidence,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    );
    assert!(decisions
        .admitted()
        .contains(&unique("stg.direct", &["k"]).id()));
    assert!(!decisions.admitted().contains(&transformed.id()));
}
