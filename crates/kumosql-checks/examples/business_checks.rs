//! Generates the two typed business checks for a pricing history and an invoice ledger.
//!
//! Prints text only: nothing is executed, written or sent anywhere. Run with:
//!
//! ```text
//! cargo run -p kumosql-checks --example business_checks
//! ```

use kumosql_checks::periods::{NullBound, PeriodOverlap};
use kumosql_checks::reconciliation::{AmountSource, AmountType, InvoiceReconciliation};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // One price per product and region at any moment; `valid_to` is exclusive and NULL while the
    // price is current.
    let prices = PeriodOverlap::new(
        "my-project.pricing.product_prices",
        ["product_id", "region"],
        "valid_from",
        "valid_to",
    )
    .null_start(NullBound::Invalid)
    .null_end(NullBound::Unbounded);
    println!("{}", prices.violation_sql()?.standalone());

    // Invoice totals match their lines to the cent.
    let invoices = InvoiceReconciliation::new(
        AmountSource::new(
            "my-project.billing.invoices",
            ["invoice_id"],
            "total_amount",
        ),
        AmountSource::new(
            "my-project.billing.invoice_lines",
            ["invoice_id"],
            "line_amount",
        ),
        "0.01".parse()?,
    );
    println!("{}", invoices.violation_sql()?.standalone());

    // What zero rows would establish about the totals: withheld, because a cent of tolerance is
    // not equality.
    let reading = invoices.exact_totals(AmountType::Numeric, AmountType::Numeric)?;
    println!("{}", serde_json::to_string_pretty(&reading)?);

    // The same rules as strict JSON requests.
    println!("{}", serde_json::to_string_pretty(&prices)?);
    println!("{}", serde_json::to_string_pretty(&invoices)?);
    Ok(())
}
