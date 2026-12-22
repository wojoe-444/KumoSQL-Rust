//! Real-world stand-in shapes: expression maps, renamed keys, one-sided scopes, grouped sides,
//! attribute-row pivots and function stand-ins. Each emitted query is pinned.

use kumosql_contracts::{
    Aggregate, ColumnMapping, GroupedSide, KeyColumn, KeyMapping, StandInContract, STAND_IN_SCHEMA,
};
use kumosql_sql::validate_generated_readonly_query;

fn parse(yaml: &str) -> StandInContract {
    StandInContract::from_yaml(yaml).unwrap()
}

fn sql_of(yaml: &str) -> String {
    let c = parse(yaml);
    let sql = c.violation_sql().unwrap();
    validate_generated_readonly_query(&sql).unwrap();
    // every shape renders as a Dataform assertion too
    let assertion = c.dataform_assertion(None).unwrap();
    assert!(assertion.source.contains(&sql));
    sql
}

fn round_trips(yaml: &str) {
    let c = parse(yaml);
    assert!(!c.is_basic());
    let json = c.to_json().unwrap();
    assert_eq!(StandInContract::from_json(&json).unwrap(), c);
    let back = c.to_yaml().unwrap();
    assert_eq!(StandInContract::from_yaml(&back).unwrap(), c);
}

fn field_error(yaml: &str) -> String {
    StandInContract::from_yaml(yaml).unwrap_err().field
}

const EXPR: &str = r#"
schema: kumosql/stand-in/v1
id: legacy_orders
stand_in: legacy.orders
canonical: core.orders
mode: equivalent
key_coverage: exact
keys:
  - stand_in: legacy_id
    canonical: order_id
  - region
column_map:
  - stand_in: CAST(amount_text AS INT64)
    canonical: amount
  - stand_in: status_code
    canonical: UPPER(TRIM(status))
"#;

const SCOPED: &str = r#"
schema: kumosql/stand-in/v1
id: eu_orders
stand_in: legacy.eu_orders
canonical: core.orders
mode: consistent
key_coverage: subset
keys: [order_id]
column_map:
  - stand_in: amount
    canonical: amount
preconditions: ["order_date >= DATE '2025-01-01'"]
stand_in_scope: ["status = 'active'"]
canonical_scope: ["region = 'eu'"]
"#;

const GROUPED_STAND_IN: &str = r#"
schema: kumosql/stand-in/v1
id: order_lines_to_orders
stand_in: legacy.order_lines
canonical: core.orders
mode: equivalent
key_coverage: exact
keys: [order_id]
grouped: true
column_map:
  - stand_in: line_amount
    canonical: amount
    aggregate: sum
    tolerance: 0.01
  - stand_in: customer_id
    canonical: customer_id
    aggregate: any_value
"#;

const GROUPED_CANONICAL: &str = r#"
schema: kumosql/stand-in/v1
id: invoice_totals_to_items
stand_in: mart.invoice_totals
canonical: billing.invoice_items
mode: consistent
key_coverage: exact
keys:
  - stand_in: invoice_id
    canonical: invoice_ref
grouped: true
grouped_side: canonical
canonical_scope: ["invoice_ref IS NOT NULL"]
column_map:
  - stand_in: first_sku
    canonical: sku
    aggregate: min
  - stand_in: any_refund
    canonical: is_refund
    aggregate: logical_or
"#;

const PIVOT: &str = r#"
schema: kumosql/stand-in/v1
id: customer_attributes
stand_in: legacy.customer_attributes
canonical: core.customers
mode: equivalent
key_coverage: exact
keys: [customer_id]
pivot:
  attribute_column: attribute_name
  value_column: attribute_value
  attributes:
    - attribute: tier
      canonical: tier
    - attribute: credit_limit
      canonical: credit_limit
      value: SAFE_CAST(attribute_value AS INT64)
"#;

const FUNCTION: &str = r#"
schema: kumosql/stand-in/v1
id: region_for_code
stand_in: util.region_for_code
canonical: ref.region_crosswalk
mode: equivalent
key_coverage: exact
keys: [code]
canonical_scope: ["active"]
stand_in_function:
  arguments: [UPPER(code)]
  output: region
"#;

const EXPR_SQL: &str = r#"WITH _kumosql_stand_in AS (
  SELECT
    `legacy_id` AS _kumosql_k0,
    `region` AS _kumosql_k1,
    (CAST(amount_text AS INT64)) AS _kumosql_v0,
    `status_code` AS _kumosql_v1,
    TRUE AS _kumosql_present
  FROM `legacy.orders`
),
_kumosql_canonical AS (
  SELECT
    `order_id` AS _kumosql_k0,
    `region` AS _kumosql_k1,
    `amount` AS _kumosql_v0,
    (UPPER(TRIM(status))) AS _kumosql_v1,
    TRUE AS _kumosql_present
  FROM `core.orders`
)
SELECT
  COALESCE(s._kumosql_k0, c._kumosql_k0) AS `legacy_id`,
  COALESCE(s._kumosql_k1, c._kumosql_k1) AS `region`,
  CASE
    WHEN s._kumosql_present IS NULL THEN 'missing_in_stand_in'
    WHEN c._kumosql_present IS NULL THEN 'missing_in_canonical'
    ELSE 'column_mismatch'
  END AS violation_reason
FROM _kumosql_stand_in AS s
FULL OUTER JOIN _kumosql_canonical AS c
  ON s._kumosql_k0 IS NOT DISTINCT FROM c._kumosql_k0 AND s._kumosql_k1 IS NOT DISTINCT FROM c._kumosql_k1
WHERE s._kumosql_present IS NULL
  OR c._kumosql_present IS NULL
  OR (
    s._kumosql_v0 IS DISTINCT FROM c._kumosql_v0
    OR s._kumosql_v1 IS DISTINCT FROM c._kumosql_v1
  )"#;

const SCOPED_SQL: &str = r#"WITH _kumosql_stand_in AS (
  SELECT
    `order_id` AS _kumosql_k0,
    `amount` AS _kumosql_v0,
    TRUE AS _kumosql_present
  FROM `legacy.eu_orders`
  WHERE (order_date >= DATE '2025-01-01') AND (status = 'active')
),
_kumosql_canonical AS (
  SELECT
    `order_id` AS _kumosql_k0,
    `amount` AS _kumosql_v0,
    TRUE AS _kumosql_present
  FROM `core.orders`
  WHERE (order_date >= DATE '2025-01-01') AND (region = 'eu')
)
SELECT
  s._kumosql_k0 AS `order_id`,
  CASE
    WHEN c._kumosql_present IS NULL THEN 'missing_in_canonical'
    ELSE 'column_mismatch'
  END AS violation_reason
FROM _kumosql_stand_in AS s
LEFT JOIN _kumosql_canonical AS c
  ON s._kumosql_k0 IS NOT DISTINCT FROM c._kumosql_k0
WHERE c._kumosql_present IS NULL
  OR (
    (s._kumosql_v0 IS NOT NULL AND c._kumosql_v0 IS NOT NULL AND s._kumosql_v0 != c._kumosql_v0)
  )"#;

const GROUPED_STAND_IN_SQL: &str = r#"WITH _kumosql_stand_in AS (
  SELECT
    `order_id` AS _kumosql_k0,
    SUM(`line_amount`) AS _kumosql_v0,
    ANY_VALUE(`customer_id`) AS _kumosql_v1,
    (COUNT(DISTINCT TO_JSON_STRING(`customer_id`)) > 1) AS _kumosql_ambiguous,
    TRUE AS _kumosql_present
  FROM `legacy.order_lines`
  GROUP BY `order_id`
),
_kumosql_canonical AS (
  SELECT
    `order_id` AS _kumosql_k0,
    `amount` AS _kumosql_v0,
    `customer_id` AS _kumosql_v1,
    TRUE AS _kumosql_present
  FROM `core.orders`
)
SELECT
  COALESCE(s._kumosql_k0, c._kumosql_k0) AS `order_id`,
  CASE
    WHEN s._kumosql_present IS NULL THEN 'missing_in_stand_in'
    WHEN c._kumosql_present IS NULL THEN 'missing_in_canonical'
    WHEN s._kumosql_ambiguous THEN 'ambiguous_stand_in_value'
    ELSE 'column_mismatch'
  END AS violation_reason
FROM _kumosql_stand_in AS s
FULL OUTER JOIN _kumosql_canonical AS c
  ON s._kumosql_k0 IS NOT DISTINCT FROM c._kumosql_k0
WHERE s._kumosql_present IS NULL
  OR c._kumosql_present IS NULL
  OR s._kumosql_ambiguous
  OR (
    ((s._kumosql_v0 IS NULL) != (c._kumosql_v0 IS NULL) OR (s._kumosql_v0 IS NOT NULL AND c._kumosql_v0 IS NOT NULL AND ABS(CAST(s._kumosql_v0 AS FLOAT64) - CAST(c._kumosql_v0 AS FLOAT64)) > 0.01))
    OR s._kumosql_v1 IS DISTINCT FROM c._kumosql_v1
  )"#;

const GROUPED_CANONICAL_SQL: &str = r#"WITH _kumosql_stand_in AS (
  SELECT
    `invoice_id` AS _kumosql_k0,
    `first_sku` AS _kumosql_v0,
    `any_refund` AS _kumosql_v1,
    TRUE AS _kumosql_present
  FROM `mart.invoice_totals`
),
_kumosql_canonical AS (
  SELECT
    `invoice_ref` AS _kumosql_k0,
    MIN(`sku`) AS _kumosql_v0,
    LOGICAL_OR(`is_refund`) AS _kumosql_v1,
    TRUE AS _kumosql_present
  FROM `billing.invoice_items`
  WHERE (invoice_ref IS NOT NULL)
  GROUP BY `invoice_ref`
)
SELECT
  COALESCE(s._kumosql_k0, c._kumosql_k0) AS `invoice_id`,
  CASE
    WHEN s._kumosql_present IS NULL THEN 'missing_in_stand_in'
    WHEN c._kumosql_present IS NULL THEN 'missing_in_canonical'
    ELSE 'column_mismatch'
  END AS violation_reason
FROM _kumosql_stand_in AS s
FULL OUTER JOIN _kumosql_canonical AS c
  ON s._kumosql_k0 IS NOT DISTINCT FROM c._kumosql_k0
WHERE s._kumosql_present IS NULL
  OR c._kumosql_present IS NULL
  OR (
    (s._kumosql_v0 IS NOT NULL AND c._kumosql_v0 IS NOT NULL AND s._kumosql_v0 != c._kumosql_v0)
    OR (s._kumosql_v1 IS NOT NULL AND c._kumosql_v1 IS NOT NULL AND s._kumosql_v1 != c._kumosql_v1)
  )"#;

const PIVOT_SQL: &str = r#"WITH _kumosql_stand_in AS (
  SELECT
    `customer_id` AS _kumosql_k0,
    ANY_VALUE(IF(`attribute_name` = 'tier', `attribute_value`, NULL)) AS _kumosql_v0,
    ANY_VALUE(IF(`attribute_name` = 'credit_limit', (SAFE_CAST(attribute_value AS INT64)), NULL)) AS _kumosql_v1,
    (COUNTIF(`attribute_name` = 'tier') > 1 OR COUNTIF(`attribute_name` = 'credit_limit') > 1) AS _kumosql_ambiguous,
    TRUE AS _kumosql_present
  FROM `legacy.customer_attributes`
  WHERE (`attribute_name` IN ('tier', 'credit_limit'))
  GROUP BY `customer_id`
),
_kumosql_canonical AS (
  SELECT
    `customer_id` AS _kumosql_k0,
    `tier` AS _kumosql_v0,
    `credit_limit` AS _kumosql_v1,
    TRUE AS _kumosql_present
  FROM `core.customers`
)
SELECT
  COALESCE(s._kumosql_k0, c._kumosql_k0) AS `customer_id`,
  CASE
    WHEN s._kumosql_present IS NULL THEN 'missing_in_stand_in'
    WHEN c._kumosql_present IS NULL THEN 'missing_in_canonical'
    WHEN s._kumosql_ambiguous THEN 'ambiguous_stand_in_value'
    ELSE 'column_mismatch'
  END AS violation_reason
FROM _kumosql_stand_in AS s
FULL OUTER JOIN _kumosql_canonical AS c
  ON s._kumosql_k0 IS NOT DISTINCT FROM c._kumosql_k0
WHERE s._kumosql_present IS NULL
  OR c._kumosql_present IS NULL
  OR s._kumosql_ambiguous
  OR (
    s._kumosql_v0 IS DISTINCT FROM c._kumosql_v0
    OR s._kumosql_v1 IS DISTINCT FROM c._kumosql_v1
  )"#;

const FUNCTION_SQL: &str = r#"WITH _kumosql_canonical AS (
  SELECT
    `code` AS _kumosql_k0,
    `region` AS _kumosql_v0,
    `util.region_for_code`((UPPER(code))) AS _kumosql_v1,
    TRUE AS _kumosql_present
  FROM `ref.region_crosswalk`
  WHERE (active)
)
SELECT
  c._kumosql_k0 AS `code`,
  'function_mismatch' AS violation_reason
FROM _kumosql_canonical AS c
WHERE c._kumosql_v1 IS DISTINCT FROM c._kumosql_v0"#;

#[test]
fn expression_maps_and_renamed_keys_compare_projected_values() {
    round_trips(EXPR);
    assert_eq!(sql_of(EXPR), EXPR_SQL);
    let c = parse(EXPR);
    assert_eq!(
        c.keys[0],
        KeyColumn::Mapped(KeyMapping {
            stand_in: "legacy_id".into(),
            canonical: "order_id".into()
        })
    );
    assert_eq!(c.keys[1], KeyColumn::from("region"));
    assert_eq!(c.keys[0].label(), Some("legacy_id"));
    assert_eq!(c.column_map[0].stand_in_column(), None);
    assert_eq!(c.column_map[1].stand_in_column(), Some("status_code"));
    assert_eq!(
        c.stand_in_columns(),
        ["legacy_id", "region", "amount_text", "status_code"]
    );
    assert_eq!(
        c.canonical_columns(),
        ["order_id", "region", "amount", "status"]
    );
    // a column that only appears inside a mapped expression is not covered for readers
    assert_eq!(
        c.covered_stand_in_columns(),
        ["legacy_id", "region", "status_code"]
    );
}

#[test]
fn one_sided_scopes_filter_only_their_side() {
    round_trips(SCOPED);
    assert_eq!(sql_of(SCOPED), SCOPED_SQL);
    let c = parse(SCOPED);
    assert_eq!(
        c.covered_stand_in_columns(),
        ["order_id", "amount", "order_date", "status"]
    );
}

#[test]
fn grouped_stand_in_aggregates_before_comparing_and_reports_ambiguous_any_value() {
    round_trips(GROUPED_STAND_IN);
    assert_eq!(sql_of(GROUPED_STAND_IN), GROUPED_STAND_IN_SQL);
    let c = parse(GROUPED_STAND_IN);
    assert_eq!(c.grouped_on(), Some(GroupedSide::StandIn));
    assert_eq!(c.column_map[0].aggregate, Some(Aggregate::Sum));
}

#[test]
fn grouped_canonical_side_rolls_the_canonical_rows_up_to_the_stand_in() {
    round_trips(GROUPED_CANONICAL);
    assert_eq!(sql_of(GROUPED_CANONICAL), GROUPED_CANONICAL_SQL);
    assert_eq!(
        parse(GROUPED_CANONICAL).grouped_on(),
        Some(GroupedSide::Canonical)
    );
}

#[test]
fn pivot_turns_attribute_rows_into_columns_and_reports_repeated_attributes() {
    round_trips(PIVOT);
    assert_eq!(sql_of(PIVOT), PIVOT_SQL);
    assert_eq!(
        parse(PIVOT).covered_stand_in_columns(),
        ["customer_id", "attribute_name", "attribute_value"]
    );
}

#[test]
fn function_stand_in_is_checked_against_its_crosswalk() {
    round_trips(FUNCTION);
    assert_eq!(sql_of(FUNCTION), FUNCTION_SQL);
    let c = parse(FUNCTION);
    assert!(c.stand_in_columns().is_empty());
    assert!(c.covered_stand_in_columns().is_empty());
    // default arguments: the key columns, in order
    let defaulted = FUNCTION.replace("  arguments: [UPPER(code)]\n", "");
    let sql = sql_of(&defaulted);
    assert!(
        sql.contains("`util.region_for_code`(`code`) AS _kumosql_v1"),
        "{sql}"
    );
    let assertion = parse(FUNCTION).dataform_assertion(None).unwrap();
    assert!(assertion.description.contains("stand-in function"));
}

#[test]
fn basic_contracts_keep_their_original_query() {
    let basic = r#"
schema: kumosql/stand-in/v1
id: orders_daily
stand_in: shop.orders_daily
canonical: shop.orders
mode: equivalent
key_coverage: exact
keys: [order_id]
column_map:
  - stand_in: revenue
    canonical: revenue
"#;
    let c = parse(basic);
    assert!(c.is_basic());
    let sql = c.violation_sql().unwrap();
    assert!(
        sql.contains("SELECT\n    *,\n    TRUE AS _kumosql_present\n  FROM `shop.orders_daily`")
    );
    assert!(sql.contains("s.`revenue` IS DISTINCT FROM c.`revenue`"));
    // serializing a basic contract writes none of the new fields
    let json = c.to_json().unwrap();
    for field in [
        "stand_in_scope",
        "canonical_scope",
        "grouped",
        "pivot",
        "stand_in_function",
        "aggregate",
    ] {
        assert!(!json.contains(field), "{field} in {json}");
    }
    // the struct-update form builds the same contract
    let built = StandInContract {
        id: "orders_daily".into(),
        stand_in: "shop.orders_daily".into(),
        canonical: "shop.orders".into(),
        keys: vec!["order_id".into()],
        column_map: vec![ColumnMapping {
            stand_in: "revenue".into(),
            canonical: "revenue".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    assert_eq!(built.schema, STAND_IN_SCHEMA);
    assert_eq!(built, c);
}

#[test]
fn invalid_shapes_are_refused_by_field_without_echoing_sql() {
    // an expression with a subquery, an aggregate, a window or a qualifier
    for (expr, field) in [
        ("(SELECT MAX(x) FROM t)", "column_map[0].stand_in"),
        ("SUM(line_amount)", "column_map[0].stand_in"),
        ("ROW_NUMBER() OVER ()", "column_map[0].stand_in"),
        ("o.amount", "column_map[0].stand_in"),
        ("RAND()", "column_map[0].stand_in"),
        ("CURRENT_USER()", "column_map[0].stand_in"),
        ("NEWID()", "column_map[0].stand_in"),
        ("amount; DROP TABLE secret_table", "column_map[0].stand_in"),
    ] {
        let yaml = SCOPED.replace(
            "  - stand_in: amount\n",
            &format!("  - stand_in: \"{expr}\"\n"),
        );
        let err = StandInContract::from_yaml(&yaml).unwrap_err();
        assert_eq!(err.field, field, "{expr}");
        assert!(!err.to_string().contains("secret_table"));
    }
    // a scope that writes or is not one predicate
    let bad_scope = SCOPED.replace("status = 'active'", "1 = 1; DELETE FROM t");
    assert_eq!(field_error(&bad_scope), "stand_in_scope[0]");
    let bad_scope = SCOPED.replace("region = 'eu'", "region =");
    assert_eq!(field_error(&bad_scope), "canonical_scope[0]");
    // grouped needs an aggregate on every mapping; an aggregate needs grouped or pivot
    let missing = GROUPED_STAND_IN.replace("    aggregate: any_value\n", "");
    assert_eq!(field_error(&missing), "column_map[1].aggregate");
    let stray = SCOPED.replace(
        "    canonical: amount\n",
        "    canonical: amount\n    aggregate: sum\n",
    );
    assert_eq!(field_error(&stray), "column_map[0].aggregate");
    let side_only = SCOPED.replace(
        "keys: [order_id]",
        "keys: [order_id]\ngrouped_side: canonical",
    );
    assert_eq!(field_error(&side_only), "grouped_side");
    // pivot: not with grouped, distinct columns, no key column, distinct attributes
    let grouped_pivot = PIVOT.replace("keys: [customer_id]", "keys: [customer_id]\ngrouped: true");
    assert_eq!(field_error(&grouped_pivot), "grouped");
    let same_cols = PIVOT.replace(
        "value_column: attribute_value",
        "value_column: attribute_name",
    );
    assert_eq!(field_error(&same_cols), "pivot.value_column");
    let key_col = PIVOT.replace(
        "attribute_column: attribute_name",
        "attribute_column: customer_id",
    );
    assert_eq!(field_error(&key_col), "pivot.attribute_column");
    let dup_attr = PIVOT.replace("attribute: credit_limit", "attribute: tier");
    assert_eq!(field_error(&dup_attr), "pivot.attributes[1].attribute");
    let no_attrs = r#"
schema: kumosql/stand-in/v1
id: p
stand_in: a.b
canonical: a.c
mode: equivalent
key_coverage: exact
keys: [k]
pivot: {attribute_column: n, value_column: v, attributes: []}
"#;
    assert_eq!(field_error(no_attrs), "pivot.attributes");
    // pivot column_map entries aggregate the attribute rows
    let pivot_map = PIVOT.replace(
        "pivot:",
        "column_map:\n  - {stand_in: segment, canonical: segment}\npivot:",
    );
    assert_eq!(field_error(&pivot_map), "column_map[0].aggregate");
    let pivot_map = PIVOT.replace(
        "pivot:",
        "column_map:\n  - {stand_in: segment, canonical: segment, aggregate: any_value}\npivot:",
    );
    let sql = sql_of(&pivot_map);
    assert!(sql.contains("ANY_VALUE(`segment`) AS _kumosql_v0"), "{sql}");
    // function stand-ins: no column_map, stand_in_scope, renamed key or subset coverage
    let with_map = FUNCTION.replace(
        "stand_in_function:",
        "column_map:\n  - {stand_in: a, canonical: b}\nstand_in_function:",
    );
    assert_eq!(field_error(&with_map), "column_map");
    let with_scope = FUNCTION.replace(
        "canonical_scope:",
        "stand_in_scope: [\"x\"]\ncanonical_scope:",
    );
    assert_eq!(field_error(&with_scope), "stand_in_scope");
    let renamed = FUNCTION.replace("keys: [code]", "keys: [{stand_in: c, canonical: code}]");
    assert_eq!(field_error(&renamed), "keys[0]");
    let subset = FUNCTION
        .replace("mode: equivalent", "mode: consistent")
        .replace("key_coverage: exact", "key_coverage: subset");
    assert_eq!(field_error(&subset), "key_coverage");
    // without column_map, pivot or function there is nothing to compare
    let empty = SCOPED.replace(
        "column_map:\n  - stand_in: amount\n    canonical: amount\n",
        "",
    );
    assert_eq!(field_error(&empty), "column_map");
    // duplicate renamed keys
    let dup = EXPR.replace(
        "  - region\n",
        "  - {stand_in: LEGACY_ID, canonical: other}\n",
    );
    assert_eq!(field_error(&dup), "keys[1].stand_in");
}

#[test]
fn date_part_keywords_are_not_read_as_columns() {
    let yaml = EXPR.replace(
        "CAST(amount_text AS INT64)",
        "DATE_DIFF(DATE_TRUNC(order_date, MONTH), shipped_on, DAY) + EXTRACT(YEAR FROM billed_on)",
    );
    assert_eq!(
        parse(&yaml).stand_in_columns(),
        [
            "legacy_id",
            "region",
            "order_date",
            "shipped_on",
            "billed_on",
            "status_code"
        ]
    );
}
