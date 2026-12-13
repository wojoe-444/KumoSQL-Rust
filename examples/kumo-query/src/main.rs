//! Analyze SQL and Dataform SQLX held in memory with `kumosql::Kumo`. No files, network or
//! warehouse are used; everything runs in this process.

use kumosql::{Kumo, QueryError};

const SCHEMA: &str = r#"{
  "shop.orders": [
    {"name": "id", "type": "INT64", "mode": "REQUIRED"},
    {"name": "amount", "type": "NUMERIC"},
    {"name": "status", "type": "STRING"}
  ]
}"#;

fn main() -> Result<(), QueryError> {
    let kumo = Kumo::new().with_schema_text(SCHEMA)?;

    // Plain SQL: individual, cached calls on one query.
    let query = kumo.query("SELECT *, amount * 2 AS doubled FROM shop.orders WHERE 1 = 1")?;
    println!("tables: {:?}", query.tables());
    println!("columns: {:?}", query.column_names());
    for column in query.types().columns.iter().flatten() {
        let ty = column.ty.as_ref().map_or("unknown".to_string(), |t| t.to_string());
        println!("  {}: {ty}", column.name.as_deref().unwrap_or("?"));
    }
    println!("static findings: {}", query.checks().findings.len());
    println!("formatted:\n{}", query.format()?.sql);
    let optimized = query.optimize();
    println!(
        "optimized ({}, admitted: {}): {}",
        optimized.status.as_str(),
        optimized.admission.permitted,
        optimized.sql
    );

    // Dataform SQLX: literal refs resolve, computed interpolations stay visible as unknowns.
    let sqlx = r#"config { type: "view" }
SELECT id, status FROM ${ref("shop", "orders")} WHERE amount > ${constants.MIN}
"#;
    let report = kumo.analyze(sqlx)?;
    let unresolved: Vec<_> = report
        .interpolations
        .iter()
        .filter(|i| !i.relation)
        .map(|i| i.text.as_str())
        .collect();
    println!("sqlx tables: {:?}", report.lineage.tables);
    println!("sqlx unresolved interpolations: {unresolved:?}");
    println!("sqlx format: {:?}", report.format.map(|f| f.changed));

    // Invalid input is an error that does not repeat the input.
    match kumo.query("SELEC nope") {
        Err(error) => println!("invalid input: {error}"),
        Ok(_) => unreachable!("not a query"),
    }
    // Update an in-memory model and read the new revision.
    let mut project = Kumo::project();
    project.add("orders", "SELECT 1 AS id").unwrap();
    let first = project.snapshot().revision();
    project.update("orders", "SELECT 1 AS order_id").unwrap();
    assert!(project.snapshot().revision() > first);
    assert_eq!(project.snapshot().output_columns("orders"), ["order_id"]);
    Ok(())
}
