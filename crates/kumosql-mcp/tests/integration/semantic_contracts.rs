//! Integration tests for the offline semantic contract and coverage MCP tools.

use super::common;

use common::{ask, fixture, project};
use serde_json::json;

#[test]
fn check_fd_contracts_validates_entity_and_pick_tie_determinism() {
    let f = fixture();
    let p = project(&f, true);
    let yaml = r#"
schema: kumosql/fd-contract/v1
id: order_region
table: shop.orders
kind: entity
determinant: [order_id]
dependents: [region_id]
---
schema: kumosql/fd-contract/v1
id: latest_status_weak
table: shop.orders
kind: pick
determinant: [customer_id]
dependents: [status]
tie_breaker:
  - column: updated_at
    direction: desc
---
schema: kumosql/fd-contract/v1
id: latest_status_strong
table: shop.orders
kind: pick
determinant: [customer_id]
dependents: [status]
tie_breaker:
  - column: updated_at
    direction: desc
  - column: order_id
    direction: asc
"#;
    let facts = json!({
        "shop.orders": {
            "unique_keys": [["order_id"]]
        }
    })
    .to_string();

    let answer = ask(
        &p,
        "check_fd_contracts",
        json!({
            "text": yaml,
            "source": "contracts.yaml",
            "facts": facts,
        }),
    );
    assert_eq!(answer["counts"]["contracts_checked"], 3);
    assert_eq!(answer["counts"]["valid"], 3);
    assert_eq!(answer["counts"]["invalid"], 0);
    assert_eq!(answer["counts"]["entity_ready"], 1);
    assert_eq!(answer["counts"]["pick_non_deterministic"], 1);
    assert_eq!(answer["counts"]["pick_deterministic"], 1);
}

#[test]
fn check_stand_ins_reports_project_consumers() {
    let f = fixture();
    let p = project(&f, true);
    let yaml = r#"
schema: kumosql/stand-in/v1
id: orders_stand_in
stand_in: acme.raw.orders
canonical: acme.core.orders_canonical
mode: equivalent
key_coverage: exact
keys: [order_id]
column_map:
  - stand_in: amount
    canonical: total_amount
"#;
    let answer = ask(
        &p,
        "check_stand_ins",
        json!({
            "text": yaml,
            "source": "stand_in.yaml",
        }),
    );
    assert_eq!(answer["counts"]["contracts_checked"], 1);
    assert_eq!(answer["counts"]["invalid_contracts"], 0);
    assert!(answer["answer"]
        .as_str()
        .unwrap()
        .contains("stand-in contract"));
}

#[test]
fn semantic_coverage_reports_layers_and_catalog_cross_checks() {
    let f = fixture();
    let p = project(&f, true);
    let malloy_text = r#"
        source: orders is bigquery.table('acme.core.customer_totals') extend {
          measure: revenue is total_amount.sum()
          measure: order_count is order_id.count()
        }
    "#;
    let catalog_text = r#"
schema: kumosql/catalog/v1
domains:
  - name: commerce
metrics:
  - name: revenue
    domain: commerce
    source_ref: orders.revenue
  - name: missing_metric
    domain: commerce
    source_ref: orders.missing_measure
tables:
  - name: acme.core.customer_totals
    domain: commerce
  - name: acme.raw.ghost_table
    domain: commerce
"#;
    let answer = ask(
        &p,
        "semantic_coverage",
        json!({
            "malloy_text": malloy_text,
            "catalog_text": catalog_text,
            "profile_text": r#"{"table_counts":{"acme.core.customer_totals":100}}"#,
        }),
    );
    assert_eq!(answer["counts"]["malloy_sources"], 1);
    assert_eq!(answer["counts"]["malloy_measures"], 2);
    assert!(answer["uncovered_measures"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "orders.order_count"));
    assert!(answer["catalog_findings"].as_array().unwrap().len() >= 2);
    assert_eq!(
        answer["profile"]["table_counts"]["acme.core.customer_totals"],
        100
    );
}
