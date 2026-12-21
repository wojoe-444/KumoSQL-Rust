//! Tests for typed functional dependency contracts (`kumosql/fd-contract/v1`).

use kumosql_contracts::{
    AsOfRule, FdContract, FdKind, NullSemantics, SortDirection, TieBreakerKey, FD_CONTRACT_SCHEMA,
};
use kumosql_facts::{Fact, Matching};
use kumosql_prover::DeterminantMatching;
use kumosql_sql::validate_generated_readonly_query;

fn entity_contract() -> FdContract {
    FdContract {
        schema: FD_CONTRACT_SCHEMA.to_owned(),
        id: "orders_customer_region".to_owned(),
        table: "shop.orders".to_owned(),
        kind: FdKind::Entity,
        determinant: vec!["customer_id".to_owned()],
        dependents: vec!["region".to_owned(), "segment".to_owned()],
        owner: Some("analytics".to_owned()),
        description: Some("Each customer maps to one region and segment".to_owned()),
        null_semantics: NullSemantics::IgnoreNulls,
        filter: None,
        tie_breaker: None,
        as_of: None,
        ..FdContract::default()
    }
}

#[test]
fn entity_fd_round_trips_json_and_yaml_and_converts_to_fact_and_prover_fd() {
    let c = entity_contract();
    let json = c.to_json().unwrap();
    let from_json = FdContract::from_json(&json).unwrap();
    assert_eq!(from_json, c);

    let yaml = c.to_yaml().unwrap();
    let from_yaml = FdContract::from_yaml(&yaml).unwrap();
    assert_eq!(from_yaml, c);

    assert_eq!(
        FdContract::from_str_auto("orders_fd.yaml", &yaml).unwrap(),
        c
    );
    assert_eq!(
        FdContract::from_str_auto("orders_fd.json", &json).unwrap(),
        c
    );

    let fact = c.to_fact().unwrap();
    let Fact::FunctionalDependency(fd) = fact else {
        panic!("expected FunctionalDependency fact");
    };
    assert_eq!(fd.scope.relation.as_str(), "shop.orders");
    assert_eq!(fd.determinant_matching, Matching::Sql);
    assert_eq!(fd.determinant.len(), 1);
    assert_eq!(fd.dependent.len(), 2);

    let prover_fd = c.to_prover_fd().unwrap();
    assert_eq!(prover_fd.determinant, vec!["customer_id"]);
    assert_eq!(prover_fd.dependent, vec!["region", "segment"]);
    assert_eq!(prover_fd.determinant_matching, DeterminantMatching::Sql);
    assert!(prover_fd.scope.is_empty());

    let sql = c.violation_sql().unwrap();
    validate_generated_readonly_query(&sql).unwrap();
    assert!(sql.contains("`shop.orders`"));
    assert!(sql.contains("COUNT(DISTINCT `region`) > 1"));

    let assertion = c.dataform_assertion(None).unwrap();
    assert_eq!(assertion.name, "fd_orders_customer_region");
    assert_eq!(assertion.file_name, "fd_orders_customer_region.sqlx");
    assert!(assertion.source.contains("type: \"assertion\""));
    validate_generated_readonly_query(&assertion.sql).unwrap();
}

#[test]
fn filtered_entity_fd_lowers_to_prover_fd_but_refuses_lossy_fact_conversion() {
    let mut c = entity_contract();
    c.null_semantics = NullSemantics::DistinctNulls;
    c.filter = Some("status = 'active' AND amount >= 0".to_owned());

    let err = c.to_fact().unwrap_err();
    assert_eq!(err.field, "filter");

    let prover_fd = c.to_prover_fd().unwrap();
    assert_eq!(
        prover_fd.determinant_matching,
        DeterminantMatching::NullSafe
    );
    assert_eq!(prover_fd.scope, vec!["status = 'active' AND amount >= 0"]);

    let sql = c.violation_sql().unwrap();
    validate_generated_readonly_query(&sql).unwrap();
    assert!(sql.contains("WHERE (status = 'active' AND amount >= 0)"));
}

#[test]
fn rollup_fd_emits_readonly_sql_for_all_null_semantics() {
    for ns in [
        NullSemantics::IgnoreNulls,
        NullSemantics::DistinctNulls,
        NullSemantics::NotNull,
    ] {
        let c = FdContract {
            schema: FD_CONTRACT_SCHEMA.to_owned(),
            id: "item_to_category".to_owned(),
            table: "my-proj.shop.items".to_owned(),
            kind: FdKind::Rollup,
            determinant: vec!["item_id".to_owned()],
            dependents: vec!["category_id".to_owned()],
            owner: None,
            description: None,
            null_semantics: ns,
            filter: None,
            tie_breaker: None,
            as_of: None,
            ..FdContract::default()
        };
        let sql = c.violation_sql().unwrap();
        validate_generated_readonly_query(&sql).unwrap();
        if ns == NullSemantics::NotNull {
            assert!(sql.contains("'null_determinant'"));
            assert!(sql.contains("UNION ALL"));
        }
        assert!(c.to_fact().is_err());
        assert!(c.to_prover_fd().is_err());
    }
}

#[test]
fn pick_fd_requires_non_empty_tie_breaker_and_emits_readonly_sql() {
    let missing = FdContract {
        schema: FD_CONTRACT_SCHEMA.to_owned(),
        id: "latest_order".to_owned(),
        table: "shop.orders".to_owned(),
        kind: FdKind::Pick,
        determinant: vec!["customer_id".to_owned()],
        dependents: vec!["revenue".to_owned()],
        owner: None,
        description: None,
        null_semantics: NullSemantics::NotNull,
        filter: None,
        tie_breaker: None,
        as_of: None,
        ..FdContract::default()
    };
    assert_eq!(missing.validate().unwrap_err().field, "tie_breaker");

    let mut empty = missing.clone();
    empty.tie_breaker = Some(Vec::new());
    assert_eq!(empty.validate().unwrap_err().field, "tie_breaker");

    let mut valid = missing;
    valid.tie_breaker = Some(vec![
        TieBreakerKey {
            column: "updated_at".to_owned(),
            direction: SortDirection::Desc,
            nulls_first: Some(false),
        },
        TieBreakerKey {
            column: "order_id".to_owned(),
            direction: SortDirection::Asc,
            nulls_first: None,
        },
    ]);
    let sql = valid.violation_sql().unwrap();
    validate_generated_readonly_query(&sql).unwrap();
    assert!(sql.contains("'duplicate_tie_breaker'"));
    assert!(sql.contains("`customer_id`, `updated_at`, `order_id`"));

    let back = FdContract::from_yaml(&valid.to_yaml().unwrap()).unwrap();
    assert_eq!(back, valid);
}

#[test]
fn as_of_fd_requires_rule_and_emits_window_and_start_sql() {
    let mut c = FdContract {
        schema: FD_CONTRACT_SCHEMA.to_owned(),
        id: "region_price_history".to_owned(),
        table: "shop.regions".to_owned(),
        kind: FdKind::AsOf,
        determinant: vec!["region_id".to_owned()],
        dependents: vec!["tax_rate".to_owned()],
        owner: None,
        description: None,
        null_semantics: NullSemantics::NotNull,
        filter: None,
        tie_breaker: None,
        as_of: None,
        ..FdContract::default()
    };
    assert_eq!(c.validate().unwrap_err().field, "as_of");

    // Start-only effective rule
    c.as_of = Some(AsOfRule {
        effective_from: "effective_from".to_owned(),
        effective_to: None,
        granularity: Some("day".to_owned()),
        inclusive_end: false,
    });
    let sql_start = c.violation_sql().unwrap();
    validate_generated_readonly_query(&sql_start).unwrap();
    assert!(sql_start.contains("'conflicting_effective_start'"));

    // Windowed half-open rule
    c.as_of = Some(AsOfRule {
        effective_from: "effective_from".to_owned(),
        effective_to: Some("effective_to".to_owned()),
        granularity: Some("timestamp".to_owned()),
        inclusive_end: false,
    });
    let sql_half_open = c.violation_sql().unwrap();
    validate_generated_readonly_query(&sql_half_open).unwrap();
    assert!(sql_half_open.contains("'overlapping_effective_window'"));
    assert!(sql_half_open.contains("'invalid_effective_window'"));
    assert!(sql_half_open.contains("a.`effective_from` < b.`effective_to`"));

    // Windowed inclusive rule
    c.as_of.as_mut().unwrap().inclusive_end = true;
    let sql_closed = c.violation_sql().unwrap();
    validate_generated_readonly_query(&sql_closed).unwrap();
    assert!(sql_closed.contains("a.`effective_from` <= b.`effective_to`"));
}

#[test]
fn rejects_unknown_fields_and_invalid_structures_without_leaking_values() {
    let unknown = r#"{
        "schema": "kumosql/fd-contract/v1",
        "id": "secret_id_123",
        "table": "shop.orders",
        "kind": "entity",
        "determinant": ["order_id"],
        "dependents": ["revenue"],
        "extra_field": "sensitive_value_xyz"
    }"#;
    let err = FdContract::from_json(unknown).unwrap_err();
    assert!(!err.to_string().contains("sensitive_value_xyz"));

    let unknown_yaml = r#"
schema: kumosql/fd-contract/v1
id: orders_fd
table: shop.orders
kind: entity
determinant: [order_id]
dependents: [revenue]
bogus: secret_token_abc
"#;
    let err = FdContract::from_yaml(unknown_yaml).unwrap_err();
    assert!(!err.to_string().contains("secret_token_abc"));

    // Overlapping determinant and dependents
    let mut overlap = entity_contract();
    overlap.dependents.push("CUSTOMER_ID".to_owned());
    assert_eq!(overlap.validate().unwrap_err().field, "dependents[2]");

    // Duplicate determinant
    let mut dup_det = entity_contract();
    dup_det.determinant.push("customer_id".to_owned());
    assert_eq!(dup_det.validate().unwrap_err().field, "determinant[1]");

    // Empty lists
    let mut empty_det = entity_contract();
    empty_det.determinant.clear();
    assert_eq!(empty_det.validate().unwrap_err().field, "determinant");

    let mut empty_dep = entity_contract();
    empty_dep.dependents.clear();
    assert_eq!(empty_dep.validate().unwrap_err().field, "dependents");

    // SQL injection in identifiers & filter
    let mut bad_table = entity_contract();
    bad_table.table = "shop.orders; DROP TABLE shop.orders".to_owned();
    let err = bad_table.validate().unwrap_err();
    assert_eq!(err.field, "table");
    assert!(!err.to_string().contains("DROP"));

    let mut bad_filter = entity_contract();
    bad_filter.filter = Some("1 = 1; DROP TABLE shop.orders".to_owned());
    let err = bad_filter.validate().unwrap_err();
    assert_eq!(err.field, "filter");
    assert!(!err.to_string().contains("DROP"));

    // Unexpected tie_breaker on entity
    let mut bad_tb = entity_contract();
    bad_tb.tie_breaker = Some(vec![TieBreakerKey {
        column: "order_id".to_owned(),
        direction: SortDirection::Asc,
        nulls_first: None,
    }]);
    assert_eq!(bad_tb.validate().unwrap_err().field, "tie_breaker");

    // Same effective_from and effective_to
    let mut bad_asof = entity_contract();
    bad_asof.kind = FdKind::AsOf;
    bad_asof.as_of = Some(AsOfRule {
        effective_from: "ts".to_owned(),
        effective_to: Some("TS".to_owned()),
        granularity: None,
        inclusive_end: false,
    });
    assert_eq!(bad_asof.validate().unwrap_err().field, "as_of.effective_to");

    // SQLX rejects ${ interpolation
    let mut sqlx_hazard = entity_contract();
    sqlx_hazard.filter = Some("region = '${ref(\"x\")}'".to_owned());
    assert!(sqlx_hazard.dataform_assertion(None).is_err());

    // Wrong schema
    let mut wrong_schema = entity_contract();
    wrong_schema.schema = "kumosql/other/v1".to_owned();
    assert_eq!(wrong_schema.validate().unwrap_err().field, "schema");
}
