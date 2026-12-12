//! Generates zero-row checks and Dataform assertions for an orders/customers contract.
//!
//! Prints text only: nothing is executed, written or sent anywhere. Run with:
//!
//! ```text
//! cargo run -p kumosql-checks --example orders_checks
//! ```

use kumosql_checks::{dataform_assertion, violation_sql, CheckOptions, TableRef};
use kumosql_facts::{col, lit, Fact, Predicate};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let facts = [
        Fact::unique("orders").columns(["order_id"]).build()?,
        // every order points at an *active* customer: the parent side carries the filter
        Fact::inclusion("orders", ["customer_id"])
            .references("customers", ["customer_id"])
            .parent_filter(Predicate::eq(col("status"), lit("active")))
            .build()?,
        Fact::functional_dependency("customers", ["customer_id"], ["region"]).build()?,
        Fact::not_null("orders", "customer_id").build()?,
        Fact::row_predicate("orders", Predicate::ge(col("amount"), lit(0)))
            .unknown_permitted()
            .build()?,
        Fact::custom("acme/monotone_sequence").build()?,
    ];

    // Plain SQL: relations are written as the table paths they are bound to.
    let sql_options = CheckOptions::new()
        .bind("orders", TableRef::table("my-project.sales.orders"))
        .bind("customers", TableRef::table("my-project.sales.customers"));
    // Dataform: relations are `${ref(...)}`, which also declares the dependency.
    let sqlx_options = CheckOptions::new()
        .bind("orders", TableRef::dataform("stg_orders"))
        .bind("customers", TableRef::dataform("stg_customers"));

    for fact in &facts {
        println!("=== {fact}");
        match violation_sql(fact, &sql_options) {
            Ok(check) => print!("{}", check.standalone()),
            Err(reason) => println!("-- no check: {reason}"),
        }
        if let Ok(assertion) = dataform_assertion(fact, &sqlx_options) {
            println!(
                "--- {} (depends on {:?})",
                assertion.file_name, assertion.dependencies
            );
            print!("{}", assertion.source);
        }
        println!();
    }
    Ok(())
}
