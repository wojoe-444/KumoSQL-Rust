//! Column agreement checks as a standalone script and a Dataform assertion.

use kumosql_checks::{dataform_assertion, violation_sql, CheckOptions, TableRef, Unsupported};
use kumosql_facts::{col, lit, Fact, Predicate};

fn fact() -> Fact {
    Fact::column_agreement("ext_orders", ["location_id"])
        .references("dim_location", ["location_id"])
        .same_columns(["region", "subregion"])
        .build()
        .unwrap()
}

#[test]
fn plain_sql_shape() {
    let check = violation_sql(&fact(), &CheckOptions::new()).unwrap();
    assert_eq!(check.kind, "column_agreement");
    assert_eq!(check.columns, ["location_id", "violating_rows"]);
    let expected = "SELECT
  _c.`location_id` AS `location_id`,
  COUNT(*) AS `violating_rows`
FROM `ext_orders` AS _c
LEFT JOIN `dim_location` AS _p
  ON _c.`location_id` = _p.`location_id`
WHERE (_c.`region` IS DISTINCT FROM _p.`region` OR _c.`subregion` IS DISTINCT FROM _p.`subregion`)
GROUP BY _c.`location_id`";
    assert_eq!(check.sql, expected);
    let script = check.standalone();
    assert!(
        script.starts_with("-- KumoSQL violation check\n"),
        "{script}"
    );
    assert!(script.trim_end().ends_with(';'), "{script}");
}

#[test]
fn matched_only_uses_an_inner_join_and_scopes_stay_in_place() {
    let f = Fact::column_agreement("ext_orders", ["location_id"])
        .references("dim_location", ["location_id"])
        .same_columns(["region"])
        .child_filter(Predicate::gt(col("order_id"), lit(0)))
        .parent_filter(Predicate::eq(col("active"), lit(true)))
        .matched_only()
        .build()
        .unwrap();
    let sql = violation_sql(&f, &CheckOptions::new()).unwrap().sql;
    assert!(sql.contains("INNER JOIN `dim_location` AS _p"), "{sql}");
    assert!(
        sql.contains("AND (_p.`active` = TRUE)\nWHERE (0 < _c.`order_id`)"),
        "{sql}"
    );
}

#[test]
fn dataform_assertion_refs_both_relations() {
    let options = CheckOptions::new().bind(
        "dim_location",
        TableRef::dataform_in("warehouse", "dim_location"),
    );
    let a = dataform_assertion(&fact(), &options).unwrap();
    assert!(
        a.name.starts_with("kumosql_column_agreement_"),
        "{}",
        a.name
    );
    assert!(a.source.contains("type: \"assertion\""), "{}", a.source);
    assert!(
        a.source.contains("${ref(\"ext_orders\")} AS _c"),
        "{}",
        a.source
    );
    assert!(
        a.source
            .contains("${ref(\"warehouse\", \"dim_location\")} AS _p"),
        "{}",
        a.source
    );
    assert_eq!(a.dependencies, ["ext_orders", "warehouse.dim_location"]);
}

#[test]
fn sqlx_hazards_and_bad_names_are_refused() {
    let hazard = Fact::column_agreement("ext_orders", ["location_id"])
        .references("dim_location", ["location_id"])
        .same_columns(["${region}"])
        .build()
        .unwrap();
    let err = dataform_assertion(&hazard, &CheckOptions::new()).unwrap_err();
    assert!(matches!(
        err.unsupported(),
        Some(Unsupported::SqlxText { what: "identifier" })
    ));
    // plain SQL quotes the same name safely
    assert!(violation_sql(&hazard, &CheckOptions::new()).is_ok());
    let bad_ref = Fact::column_agreement("ext orders", ["location_id"])
        .references("dim_location", ["location_id"])
        .same_columns(["region"])
        .build()
        .unwrap();
    let err = dataform_assertion(&bad_ref, &CheckOptions::new()).unwrap_err();
    assert!(matches!(
        err.unsupported(),
        Some(Unsupported::DataformName { .. })
    ));
    // a diagnostic names structure, never values
    assert!(!err.to_string().contains("north"));
}
