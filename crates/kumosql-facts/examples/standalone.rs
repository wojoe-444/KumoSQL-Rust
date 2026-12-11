//! Facts without Dataform.
//!
//! Declares a few contracts for an orders/customers pair with the Rust builder, replays them
//! against a tiny in-memory instance, records a derivation with two alternative supports,
//! explains it, and round-trips the graph through JSON. Run with:
//!
//! ```text
//! cargo run -p kumosql-facts --example standalone
//! ```

use kumosql_facts::{col, lit, row, Fact, FactGraph, Instance, Predicate, Value};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Contracts a team might declare by hand.
    let orders_pk = Fact::unique("orders").columns(["order_id"]).build()?;
    let customer_pk = Fact::unique("customers").columns(["customer_id"]).build()?;
    let order_coverage = Fact::inclusion("orders", ["customer_id"])
        .references("customers", ["customer_id"])
        .parent_filter(Predicate::eq(col("status"), lit("active")))
        .build()?;
    let customer_fd =
        Fact::functional_dependency("customers", ["customer_id"], ["region"]).build()?;
    let order_id_not_null = Fact::not_null("orders", "order_id").build()?;

    // Replay them on sample rows. Violations name rows by index, never by value.
    let instance = Instance::new()
        .with_rows(
            "orders",
            vec![
                row([("order_id", Value::Int(1)), ("customer_id", Value::Int(10))]),
                row([("order_id", Value::Int(2)), ("customer_id", Value::Int(20))]),
            ],
        )
        .with_rows(
            "customers",
            vec![
                row([
                    ("customer_id", Value::Int(10)),
                    ("status", "active".into()),
                    ("region", "EU".into()),
                ]),
                row([
                    ("customer_id", Value::Int(20)),
                    ("status", "churned".into()),
                    ("region", "US".into()),
                ]),
            ],
        );
    for fact in [
        &orders_pk,
        &customer_pk,
        &order_coverage,
        &customer_fd,
        &order_id_not_null,
    ] {
        let violations = fact.check(&instance)?;
        println!("{} -> {} violation(s)", fact, violations.len());
        for v in violations {
            println!("    {:?} in {}: rows {:?}", v.reason, v.relation, v.rows);
        }
    }

    // A derivation graph: `customer_pk` and a staging contract are the givens; the same
    // downstream guarantee follows two different ways.
    let mut graph = FactGraph::new();
    let pk = graph.assume(customer_pk)?;
    let staged = graph.assume(
        Fact::unique("stg_customers")
            .columns(["customer_id"])
            .build()?,
    )?;
    let goal = Fact::unique("dim_customers")
        .columns(["customer_id"])
        .build()?;
    let goal_id = graph.derive(goal.clone(), "copy-through/customers", [pk.clone()])?;
    graph.derive(goal, "copy-through/stg_customers", [staged])?;

    // Disabling one contract does not lose the proof: another derivation still supports it.
    assert!(graph.lost_without(&[pk])?.iter().all(|id| id != &goal_id));
    println!("\n{}", graph.explain(&goal_id)?.render());

    // The graph is plain data.
    let json = serde_json::to_string_pretty(&graph)?;
    let back: FactGraph = serde_json::from_str(&json)?;
    assert_eq!(back, graph);
    println!(
        "serialized {} facts, {} bytes of JSON",
        back.len(),
        json.len()
    );
    Ok(())
}
