//! Relational checks for an order pipeline: each order has exactly one customer, each order has
//! at most one shipment, and no order is both active and archived.
//!
//! Prints text only: nothing is executed, written or sent anywhere. Run with:
//!
//! ```text
//! cargo run -p kumosql-checks --example relational_checks
//! ```

use kumosql_checks::relational::{
    DisjointKeysCheck, JoinMatchCheck, KeySide, MatchBounds, RelationalCheck,
};
use kumosql_checks::{CheckOptions, TableRef};
use kumosql_facts::{col, lit, row, Instance, Matching, Predicate, Value};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let checks: Vec<RelationalCheck> = vec![
        // A customer lookup must neither drop an order nor duplicate it.
        JoinMatchCheck::new(
            KeySide::new("orders", ["customer_id"]),
            KeySide::new("customers", ["customer_id"])
                .filter(Predicate::eq(col("is_current"), lit(true))),
        )
        .bounds(MatchBounds::exactly_one())
        .into(),
        // Orders without a shipment are fine; two shipments would double revenue in a join.
        JoinMatchCheck::new(
            KeySide::new("orders", ["order_id"]),
            KeySide::new("shipments", ["order_id"]),
        )
        .bounds(MatchBounds::at_most_one())
        .into(),
        // An order lives in the active table or in the archive, never both.
        DisjointKeysCheck::new(
            KeySide::new("orders", ["region", "order_id"]),
            KeySide::new("orders_archive", ["region_code", "id"]),
        )
        .matching(Matching::Sql)
        .into(),
    ];

    let options = CheckOptions::new()
        .bind("orders", TableRef::table("my-project.sales.orders"))
        .bind("customers", TableRef::table("my-project.sales.customers"))
        .bind("shipments", TableRef::table("my-project.sales.shipments"))
        .bind(
            "orders_archive",
            TableRef::table("my-project.archive.orders"),
        );

    for check in &checks {
        println!("=== input: {}", serde_json::to_string(check)?);
        print!("{}", check.violation_sql(&options)?.standalone());
        println!();
    }

    // The same checks on a tiny in-memory instance, with the reference semantics.
    let instance = Instance::new()
        .with_rows(
            "orders",
            vec![
                row([
                    ("order_id", Value::from(1)),
                    ("customer_id", Value::from(10)),
                    ("region", Value::from("EU")),
                ]),
                row([
                    ("order_id", Value::from(2)),
                    ("customer_id", Value::from(11)),
                    ("region", Value::from("EU")),
                ]),
                row([
                    ("order_id", Value::from(3)),
                    ("customer_id", Value::Null),
                    ("region", Value::from("US")),
                ]),
            ],
        )
        .with_rows(
            "customers",
            vec![
                row([
                    ("customer_id", Value::from(10)),
                    ("is_current", Value::from(true)),
                ]),
                row([
                    ("customer_id", Value::from(11)),
                    ("is_current", Value::from(true)),
                ]),
                row([
                    ("customer_id", Value::from(11)),
                    ("is_current", Value::from(true)),
                ]),
            ],
        )
        .with_rows("shipments", vec![row([("order_id", Value::from(1))])])
        .with_rows(
            "orders_archive",
            vec![row([
                ("region_code", Value::from("EU")),
                ("id", Value::from(2)),
            ])],
        );
    let RelationalCheck::JoinMatch(customer) = &checks[0] else {
        unreachable!()
    };
    // Order 2 fans out (customer 11 is current twice); order 3 has a NULL customer.
    println!("customer lookup: {:?}", customer.evaluate(&instance)?);
    let RelationalCheck::DisjointKeys(archive) = &checks[2] else {
        unreachable!()
    };
    // Order (EU, 2) is in both tables.
    println!("archive overlap: {:?}", archive.evaluate(&instance)?);
    Ok(())
}
