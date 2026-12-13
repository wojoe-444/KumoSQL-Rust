//! An editor keeping a Dataform project open in memory while the user types.
//!
//! Run with `cargo run -p kumosql-pipeline --example editor_session`. Nothing is read from or
//! written to disk and no connection is opened: the documents below stand in for editor buffers.

use kumosql_pipeline::session::{BuildMode, ProjectSession, SessionLimits, SessionOptions};
use kumosql_pipeline::ColumnRef;

fn show(session: &mut ProjectSession, what: &str) {
    let snapshot = session.snapshot();
    let report = snapshot.build_report();
    let mode = match &report.mode {
        BuildMode::Incremental => "incremental".to_string(),
        BuildMode::Full { reason } => format!("full rebuild ({reason})"),
    };
    println!("== {what} (revision {})", snapshot.revision());
    println!(
        "   {mode}: {} part(s); analysed {:?}; reused {:?}",
        report.parts, report.analysed_models, report.reused_models
    );
    for d in snapshot.diagnostics() {
        println!("   diagnostic {} [{}]: {}", d.model, d.code, d.message);
    }
}

fn main() {
    // The editor owns the session; limits bound what one project may hold in memory.
    let mut session = ProjectSession::with_options(SessionOptions {
        limits: SessionLimits {
            max_documents: 500,
            max_document_bytes: 512 * 1024,
            max_total_bytes: 32 * 1024 * 1024,
        },
        ..SessionOptions::default()
    });

    // Opening the project: one document per editor buffer.
    session
        .add(
            "raw.orders",
            "CREATE TABLE raw.orders (order_id INT64, customer_id INT64, amount NUMERIC)",
        )
        .unwrap();
    session
        .add(
            "raw.customers",
            "CREATE TABLE raw.customers (customer_id INT64, region STRING)",
        )
        .unwrap();
    session
        .add(
            "definitions/orders_by_region.sqlx",
            r#"config { type: "table", schema: "mart", name: "orders_by_region" }
SELECT c.region, SUM(o.amount) AS revenue
FROM raw.orders o JOIN raw.customers c USING (customer_id)
GROUP BY c.region"#,
        )
        .unwrap();
    session
        .add(
            "mart.top_regions",
            "SELECT region, revenue FROM mart.orders_by_region WHERE revenue > 1000",
        )
        .unwrap();
    session
        .add(
            "web.daily_views",
            "SELECT DATE(ts) AS day, COUNT(*) AS views FROM raw.page_views GROUP BY day",
        )
        .unwrap();
    show(&mut session, "project opened");

    // Hover: where does a column come from, and what reads it?
    {
        let snapshot = session.snapshot();
        let revenue = ColumnRef::new("mart.top_regions", "revenue");
        let trace = snapshot.trace_column(&revenue);
        println!(
            "   mart.top_regions.revenue comes from {:?}",
            trace.upstream
        );
        let impact = snapshot.column_impact(&ColumnRef::new("raw.orders", "amount"));
        println!("   raw.orders.amount feeds {impact:?}");
        let affected = snapshot.affected_models("raw.customers").unwrap();
        for node in affected {
            println!(
                "   editing raw.customers affects {} ({}) at distance {}",
                node.key, node.id, node.distance
            );
        }
    }
    let node = session.snapshot().node_id("mart.top_regions").unwrap();

    // The user types an unfinished query: the snapshot reports it, never the old success.
    session
        .update(
            "mart.top_regions",
            "SELECT region, revenue FROM mart.orders_by_region WHERE",
        )
        .unwrap();
    show(&mut session, "half-typed edit");

    // The user finishes typing; the unrelated web part is reused.
    session
        .update(
            "mart.top_regions",
            "SELECT region, revenue, revenue / 1000 AS revenue_k FROM mart.orders_by_region",
        )
        .unwrap();
    show(&mut session, "edit finished");
    assert_eq!(session.snapshot().node_id("mart.top_regions"), Some(node));

    // A schema arrives for a table the project reads: every part is analysed again.
    session
        .set_schema_ddl("CREATE TABLE raw.page_views (ts TIMESTAMP, url STRING)")
        .unwrap();
    show(&mut session, "schema added");

    // Closing a buffer removes its document.
    session.remove("web.daily_views").unwrap();
    show(&mut session, "buffer closed");

    let stats = session.stats();
    println!(
        "== totals: {} builds ({} full), {} models analysed, {} reused",
        stats.builds, stats.full_rebuilds, stats.models_analysed, stats.models_reused
    );

    // Too large a buffer is refused and the session is left as it was.
    let huge = "SELECT 1 AS x".repeat(100_000);
    let refused = session.add("too_big", huge).unwrap_err();
    println!("== refused: {refused}");
}
