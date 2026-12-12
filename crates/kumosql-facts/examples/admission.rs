//! Which facts may a proof rest on, and why.
//!
//! A conclusion needs two premises. One is verified by an assertion run, one is only
//! declared in a contract file. Run with:
//!
//! ```text
//! cargo run -p kumosql-facts --example admission
//! ```

use kumosql_facts::{
    admit, col, AdmissionContext, Evidence, EvidenceTable, Fact, FactGraph, Observation,
    Population, Predicate, SelectionPolicy, Timestamp,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut graph = FactGraph::new();
    let mut evidence = EvidenceTable::new();

    let customer = Fact::not_null("orders", "customer_id").build()?;
    let order = Fact::not_null("orders", "order_id").build()?;
    let both = Fact::row_predicate(
        "orders",
        Predicate::is_not_null(col("customer_id")).and(Predicate::is_not_null(col("order_id"))),
    )
    .build()?;

    let t = Timestamp::from_unix_seconds;
    graph.assume(customer.clone())?;
    graph.assume(order.clone())?;
    evidence.attach_to(
        &customer,
        Evidence::asserted("assertions/customer_id").observed(
            Observation::passed(customer.id(), t(1_000)).with_population(Population::NonEmpty),
        ),
    )?;
    evidence.attach_to(&order, Evidence::declared("contracts/orders.yml"))?;
    let goal = graph.derive(both, "conjunction", [customer.id(), order.id()])?;

    let ctx = AdmissionContext::new().at(t(1_300));
    for policy in [
        SelectionPolicy::strict().with_max_observation_age(3_600),
        SelectionPolicy::contractual().with_max_observation_age(3_600),
    ] {
        let report = admit(&graph, &evidence, policy, &ctx);
        println!("authorizes: {}", report.authorizes(&goal));
        println!("{}", report.explain(&graph, &goal)?.render());
    }
    Ok(())
}
