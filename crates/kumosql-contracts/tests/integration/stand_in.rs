//! Tests for typed stand-in equivalence contracts (`kumosql/stand-in/v1`).

use kumosql_contracts::{
    ColumnMapping, KeyCoverage, StandInContract, StandInMode, STAND_IN_SCHEMA,
};
use kumosql_sql::validate_generated_readonly_query;

fn equiv_contract() -> StandInContract {
    StandInContract {
        schema: STAND_IN_SCHEMA.to_owned(),
        id: "orders_daily_stand_in".to_owned(),
        stand_in: "shop.orders_daily".to_owned(),
        canonical: "shop.orders".to_owned(),
        mode: StandInMode::Equivalent,
        key_coverage: KeyCoverage::Exact,
        keys: vec!["order_id".into()],
        column_map: vec![
            ColumnMapping {
                stand_in: "customer_id".to_owned(),
                canonical: "customer_id".to_owned(),
                tolerance: None,
                ..Default::default()
            },
            ColumnMapping {
                stand_in: "net_revenue".to_owned(),
                canonical: "revenue".to_owned(),
                tolerance: Some(0.01),
                ..Default::default()
            },
        ],
        preconditions: vec!["order_date >= DATE '2025-01-01'".to_owned()],
        owner: Some("platform".to_owned()),
        description: Some("Daily stand-in matches canonical orders".to_owned()),
        ..Default::default()
    }
}

#[test]
fn equivalent_stand_in_round_trips_and_emits_full_outer_join_sql() {
    let c = equiv_contract();
    let json = c.to_json().unwrap();
    assert_eq!(StandInContract::from_json(&json).unwrap(), c);

    let yaml = c.to_yaml().unwrap();
    assert_eq!(StandInContract::from_yaml(&yaml).unwrap(), c);
    assert_eq!(
        StandInContract::from_str_auto("stand_in.yaml", &yaml).unwrap(),
        c
    );
    assert_eq!(
        StandInContract::from_str_auto("stand_in.json", &json).unwrap(),
        c
    );

    let sql = c.violation_sql().unwrap();
    validate_generated_readonly_query(&sql).unwrap();
    assert!(sql.contains("FULL OUTER JOIN"));
    assert!(sql.contains("`shop.orders_daily`"));
    assert!(sql.contains("`shop.orders`"));
    assert!(sql.contains("WHERE (order_date >= DATE '2025-01-01')"));
    assert!(sql.contains("IS DISTINCT FROM"));
    assert!(sql.contains("> 0.01"));
    assert!(sql.contains("'missing_in_canonical'"));
    assert!(sql.contains("'missing_in_stand_in'"));

    let assertion = c.dataform_assertion(None).unwrap();
    assert_eq!(assertion.name, "stand_in_orders_daily_stand_in");
    assert_eq!(assertion.file_name, "stand_in_orders_daily_stand_in.sqlx");
    assert!(assertion.source.contains("type: \"assertion\""));
    validate_generated_readonly_query(&assertion.sql).unwrap();
}

#[test]
fn consistent_stand_in_supports_subset_exact_and_superset() {
    let mut c = equiv_contract();
    c.mode = StandInMode::Consistent;

    c.key_coverage = KeyCoverage::Subset;
    let subset_sql = c.violation_sql().unwrap();
    validate_generated_readonly_query(&subset_sql).unwrap();
    assert!(subset_sql.contains("LEFT JOIN _kumosql_canonical"));
    assert!(subset_sql.contains("'missing_in_canonical'"));
    assert!(!subset_sql.contains("'missing_in_stand_in'"));
    assert!(subset_sql.contains("s.`customer_id` IS NOT NULL AND c.`customer_id` IS NOT NULL"));

    c.key_coverage = KeyCoverage::Exact;
    let exact_sql = c.violation_sql().unwrap();
    validate_generated_readonly_query(&exact_sql).unwrap();
    assert!(exact_sql.contains("FULL OUTER JOIN"));

    c.key_coverage = KeyCoverage::Superset;
    let superset_sql = c.violation_sql().unwrap();
    validate_generated_readonly_query(&superset_sql).unwrap();
    assert!(superset_sql.contains("LEFT JOIN _kumosql_stand_in"));
    assert!(superset_sql.contains("'missing_in_stand_in'"));
}

#[test]
fn rejects_invalid_stand_in_contracts_without_leaking_values() {
    // equivalent requires exact
    let mut bad_cov = equiv_contract();
    bad_cov.key_coverage = KeyCoverage::Subset;
    assert_eq!(bad_cov.validate().unwrap_err().field, "key_coverage");

    bad_cov.key_coverage = KeyCoverage::Superset;
    assert_eq!(bad_cov.validate().unwrap_err().field, "key_coverage");

    // stand_in == canonical
    let mut same_table = equiv_contract();
    same_table.canonical = same_table.stand_in.clone();
    assert_eq!(same_table.validate().unwrap_err().field, "canonical");

    // duplicate keys
    let mut dup_key = equiv_contract();
    dup_key.keys.push("ORDER_ID".into());
    assert_eq!(dup_key.validate().unwrap_err().field, "keys[1]");

    // empty keys / column_map
    let mut empty_keys = equiv_contract();
    empty_keys.keys.clear();
    assert_eq!(empty_keys.validate().unwrap_err().field, "keys");

    let mut empty_map = equiv_contract();
    empty_map.column_map.clear();
    assert_eq!(empty_map.validate().unwrap_err().field, "column_map");

    // duplicate source / target column mappings
    let mut dup_src = equiv_contract();
    dup_src.column_map.push(ColumnMapping {
        stand_in: "customer_id".to_owned(),
        canonical: "other_id".to_owned(),
        tolerance: None,
        ..Default::default()
    });
    assert_eq!(
        dup_src.validate().unwrap_err().field,
        "column_map[2].stand_in"
    );

    let mut dup_dst = equiv_contract();
    dup_dst.column_map.push(ColumnMapping {
        stand_in: "other_id".to_owned(),
        canonical: "customer_id".to_owned(),
        tolerance: None,
        ..Default::default()
    });
    assert_eq!(
        dup_dst.validate().unwrap_err().field,
        "column_map[2].canonical"
    );

    // invalid tolerance
    let mut neg_tol = equiv_contract();
    neg_tol.column_map[1].tolerance = Some(-0.5);
    assert_eq!(
        neg_tol.validate().unwrap_err().field,
        "column_map[1].tolerance"
    );

    let mut nan_tol = equiv_contract();
    nan_tol.column_map[1].tolerance = Some(f64::NAN);
    assert_eq!(
        nan_tol.validate().unwrap_err().field,
        "column_map[1].tolerance"
    );

    // SQL injection in identifier / precondition
    let mut bad_ident = equiv_contract();
    bad_ident.keys[0] = "order_id` OR 1=1--".into();
    let err = bad_ident.validate().unwrap_err();
    assert_eq!(err.field, "keys[0]");
    assert!(!err.to_string().contains("order_id"));

    let mut bad_pre = equiv_contract();
    bad_pre.preconditions = vec!["1 = 1; DROP TABLE shop.orders".to_owned()];
    let err = bad_pre.validate().unwrap_err();
    assert_eq!(err.field, "preconditions[0]");
    assert!(!err.to_string().contains("DROP"));

    // unknown field in JSON & YAML
    let unknown_json = r#"{
        "schema": "kumosql/stand-in/v1",
        "id": "s",
        "stand_in": "shop.items",
        "canonical": "shop.orders",
        "mode": "equivalent",
        "key_coverage": "exact",
        "keys": ["order_id"],
        "column_map": [{"stand_in": "revenue", "canonical": "revenue"}],
        "unexpected": "secret_val_999"
    }"#;
    let err = StandInContract::from_json(unknown_json).unwrap_err();
    assert!(!err.to_string().contains("secret_val_999"));

    // wrong schema
    let mut wrong_schema = equiv_contract();
    wrong_schema.schema = "kumosql/other/v1".to_owned();
    assert_eq!(wrong_schema.validate().unwrap_err().field, "schema");
}
