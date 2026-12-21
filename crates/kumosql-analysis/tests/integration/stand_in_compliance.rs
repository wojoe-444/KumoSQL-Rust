//! `check_stand_in_compliance` with contracts beyond the basic shape, and the models that build
//! the canonical table. Generic `shop.*` fixtures.

use super::common::schema;

use std::collections::BTreeMap;

use kumosql_analysis::semantic_contracts::{
    canonical_owners, check_stand_in_compliance, ConsumerComplianceStatus, StandInComplianceReport,
};
use kumosql_contracts::stand_in::StandInContract;
use kumosql_pipeline::{Model, ModelKind, Pipeline, Target};

fn pipeline() -> Pipeline {
    let models = vec![
        // the stand-in, a model with known output columns
        Model::new(
            Target::new("shop", "legacy", "orders_v1"),
            ModelKind::Table,
            "SELECT order_id AS legacy_id, CAST(amount AS STRING) AS amount_text, amount, status FROM shop.raw.orders",
        ),
        // the canonical table, built from the stand-in
        Model::new(
            Target::new("shop", "core", "orders"),
            ModelKind::Table,
            "SELECT legacy_id AS order_id, amount AS total_amount, status FROM shop.legacy.orders_v1 WHERE status = 'active'",
        ),
        Model::new(
            Target::new("shop", "mart", "scoped_reader"),
            ModelKind::View,
            "SELECT legacy_id, amount FROM shop.legacy.orders_v1 WHERE status = 'active'",
        ),
        Model::new(
            Target::new("shop", "mart", "raw_text_reader"),
            ModelKind::View,
            "SELECT legacy_id, amount_text FROM shop.legacy.orders_v1",
        ),
    ];
    let sources = vec![Target::new("shop", "raw", "orders")];
    let src_schema = schema(&[(
        "shop.raw.orders",
        &[
            ("order_id", "INT64"),
            ("amount", "INT64"),
            ("status", "STRING"),
        ],
    )]);
    Pipeline::new(models, sources, src_schema)
}

fn contract(extra: &str) -> StandInContract {
    StandInContract::from_yaml(&format!(
        r#"
schema: kumosql/stand-in/v1
id: orders_v1
stand_in: shop.legacy.orders_v1
canonical: shop.core.orders
mode: equivalent
key_coverage: exact
keys:
  - stand_in: legacy_id
    canonical: order_id
column_map:
  - stand_in: amount
    canonical: total_amount
  - stand_in: SAFE_CAST(amount_text AS INT64)
    canonical: total_amount * 1
stand_in_scope: ["status = 'active'"]
{extra}"#
    ))
    .unwrap()
}

fn by_model(report: &StandInComplianceReport) -> BTreeMap<&str, ConsumerComplianceStatus> {
    report
        .findings
        .iter()
        .map(|f| (f.consumer_model.as_str(), f.status))
        .collect()
}

#[test]
fn the_model_that_builds_the_canonical_table_is_not_judged_as_a_consumer() {
    let pipeline = pipeline();
    let c = contract("");
    let owners = canonical_owners(&c, &pipeline);
    assert_eq!(owners.into_iter().collect::<Vec<_>>(), ["shop.core.orders"]);
    let report = check_stand_in_compliance(&[c], &pipeline);
    let statuses = by_model(&report);
    assert!(!statuses.contains_key("shop.core.orders"), "{report:#?}");
    assert_eq!(report.excluded_consumers.len(), 1);
    assert_eq!(report.excluded_consumers[0].model, "shop.core.orders");
}

#[test]
fn renamed_keys_and_scope_columns_are_covered_but_expression_only_columns_are_not() {
    let pipeline = pipeline();
    let report = check_stand_in_compliance(&[contract("")], &pipeline);
    let statuses = by_model(&report);
    // reads the renamed key, a mapped column, and the scope's own column
    assert_eq!(
        statuses["shop.mart.scoped_reader"],
        ConsumerComplianceStatus::Compliant
    );
    // `amount_text` appears only inside a mapped expression: its raw value is not stated
    assert_eq!(
        statuses["shop.mart.raw_text_reader"],
        ConsumerComplianceStatus::NonCompliant
    );
    let finding = report
        .findings
        .iter()
        .find(|f| f.consumer_model == "shop.mart.raw_text_reader")
        .unwrap();
    assert_eq!(finding.unmapped_columns, ["amount_text"]);
    assert!(finding
        .reason
        .as_deref()
        .unwrap()
        .contains("only inside a mapped expression"));
}

#[test]
fn contract_columns_the_models_do_not_output_are_reported() {
    let pipeline = pipeline();
    let report = check_stand_in_compliance(
        &[contract("canonical_scope: [\"is_current\"]\n")],
        &pipeline,
    );
    let issues: Vec<(&str, &str)> = report
        .column_issues
        .iter()
        .map(|i| (i.side.as_str(), i.column.as_str()))
        .collect();
    assert_eq!(issues, [("canonical", "is_current")], "{report:#?}");
    assert_eq!(report.column_issues[0].model, "shop.core.orders");
}

#[test]
fn a_function_stand_in_is_validated_but_has_no_table_readers() {
    let pipeline = pipeline();
    let function = StandInContract::from_yaml(
        r#"
schema: kumosql/stand-in/v1
id: status_label
stand_in: shop.util.status_label
canonical: shop.core.orders
mode: consistent
key_coverage: superset
keys: [order_id]
stand_in_function:
  arguments: [status]
  output: status
"#,
    )
    .unwrap();
    let report = check_stand_in_compliance(&[function], &pipeline);
    assert_eq!(report.contracts_checked, 1);
    assert!(report.findings.is_empty());
    assert!(report.column_issues.is_empty());
}
