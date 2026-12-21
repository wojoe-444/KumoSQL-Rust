//! `shared-core` marks a rewrite proven only on an admitted proof.

use kumosql_pipeline::{Model, ModelKind, Pipeline, SourceSchema, Target};
use kumosql_refactor::shared_core_advice::{suggest_shared_cores, SharedCoresOptions};

#[test]
fn only_admitted_proofs_leave_the_hypothesis_status() {
    let mut schema = SourceSchema::new();
    for (table, columns) in [
        (
            "p.raw.shipments",
            ["shipment_id", "order_id", "carrier_id", "kg"],
        ),
        ("p.raw.orders", ["order_id", "status", "region", "gross"]),
    ] {
        let columns = columns.map(|c| (c.to_string(), "INT64".to_string()));
        schema.insert(table.into(), columns.into_iter().collect());
    }
    let from = "FROM p.raw.shipments AS s LEFT JOIN p.raw.orders AS o ON s.order_id = o.order_id";
    let model =
        |name: &str, sql: String| Model::new(Target::new("p", "rpt", name), ModelKind::Table, sql);
    let pipeline = Pipeline::new(
        [
            model(
                "core",
                format!("SELECT s.shipment_id, s.kg, o.status, o.region AS area {from}"),
            ),
            model(
                "plain",
                format!("SELECT s.shipment_id, o.region, o.status {from}"),
            ),
            model(
                "ranked",
                format!("SELECT s.shipment_id, ROW_NUMBER() OVER (ORDER BY s.kg) AS n {from}"),
            ),
        ],
        vec![
            Target::new("p", "raw", "shipments"),
            Target::new("p", "raw", "orders"),
        ],
        schema,
    );
    let out = suggest_shared_cores(&pipeline, &SharedCoresOptions::default());
    let cluster = &out.clusters[0];
    assert_eq!(cluster.base.table, "p.rpt.core");
    let status: Vec<(&str, &str)> = cluster
        .consumers
        .iter()
        .map(|c| (c.model.as_str(), c.status))
        .collect();
    assert_eq!(
        status,
        [("p.rpt.plain", "proven"), ("p.rpt.ranked", "hypothesis")]
    );
}
