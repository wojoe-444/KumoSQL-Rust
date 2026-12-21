//! JSON Schema (Draft 2020-12) validation and `kumosql check` zero-tie sanity for typed FD
//! and stand-in contracts.

use std::path::Path;

use serde_json::{json, Value};

fn workspace_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
}

fn load_schema(rel: &str) -> (String, Value) {
    let text = std::fs::read_to_string(workspace_root().join(rel)).unwrap();
    let val: Value = serde_json::from_str(&text).unwrap();
    (text, val)
}

#[test]
fn typed_contract_schemas_are_valid_draft_2020_12_and_in_sync() {
    for (contracts_rel, api_rel, schema_id) in [
        (
            "crates/kumosql-contracts/schemas/fd-contract.schema.json",
            "crates/kumosql-api/schemas/v1/requests/fd-contract.schema.json",
            "kumosql/fd-contract/v1",
        ),
        (
            "crates/kumosql-contracts/schemas/stand-in.schema.json",
            "crates/kumosql-api/schemas/v1/requests/stand-in.schema.json",
            "kumosql/stand-in/v1",
        ),
    ] {
        let (a_text, a_val) = load_schema(contracts_rel);
        let (b_text, _b_val) = load_schema(api_rel);
        assert_eq!(a_text, b_text, "{contracts_rel} and {api_rel} drifted");
        assert_eq!(
            a_val["$schema"],
            "https://json-schema.org/draft/2020-12/schema"
        );
        assert_eq!(a_val["properties"]["schema"]["const"], schema_id);
        assert_eq!(a_val["additionalProperties"], false);
        jsonschema::meta::validate(&a_val).unwrap();
        jsonschema::validator_for(&a_val).unwrap();
    }
}

#[test]
fn fd_contract_schema_accepts_valid_and_rejects_invalid_documents() {
    let (_, schema) = load_schema("crates/kumosql-api/schemas/v1/requests/fd-contract.schema.json");
    let v = jsonschema::validator_for(&schema).unwrap();

    let valid_entity = json!({
        "schema": "kumosql/fd-contract/v1",
        "id": "orders_customer_region",
        "table": "shop.orders",
        "kind": "entity",
        "determinant": ["customer_id"],
        "dependents": ["region"]
    });
    assert!(v.is_valid(&valid_entity));

    let valid_pick = json!({
        "schema": "kumosql/fd-contract/v1",
        "id": "latest_order",
        "table": "shop.orders",
        "kind": "pick",
        "determinant": ["customer_id"],
        "dependents": ["revenue"],
        "tie_breaker": [{"column": "updated_at", "direction": "desc"}]
    });
    assert!(v.is_valid(&valid_pick));

    let pick_missing_tb = json!({
        "schema": "kumosql/fd-contract/v1",
        "id": "latest_order",
        "table": "shop.orders",
        "kind": "pick",
        "determinant": ["customer_id"],
        "dependents": ["revenue"]
    });
    assert!(!v.is_valid(&pick_missing_tb));

    let as_of_missing_rule = json!({
        "schema": "kumosql/fd-contract/v1",
        "id": "price_history",
        "table": "shop.regions",
        "kind": "as_of",
        "determinant": ["region_id"],
        "dependents": ["tax_rate"]
    });
    assert!(!v.is_valid(&as_of_missing_rule));

    let mut extra = valid_entity;
    extra["extra"] = json!(true);
    assert!(!v.is_valid(&extra));
}

#[test]
fn stand_in_schema_accepts_valid_and_rejects_invalid_documents() {
    let (_, schema) = load_schema("crates/kumosql-api/schemas/v1/requests/stand-in.schema.json");
    let v = jsonschema::validator_for(&schema).unwrap();

    let valid_equiv = json!({
        "schema": "kumosql/stand-in/v1",
        "id": "orders_daily",
        "stand_in": "shop.orders_daily",
        "canonical": "shop.orders",
        "mode": "equivalent",
        "key_coverage": "exact",
        "keys": ["order_id"],
        "column_map": [{"stand_in": "revenue", "canonical": "revenue", "tolerance": 0.01}]
    });
    assert!(v.is_valid(&valid_equiv));

    let valid_consistent = json!({
        "schema": "kumosql/stand-in/v1",
        "id": "orders_subset",
        "stand_in": "shop.orders_recent",
        "canonical": "shop.orders",
        "mode": "consistent",
        "key_coverage": "subset",
        "keys": ["order_id"],
        "column_map": [{"stand_in": "revenue", "canonical": "revenue"}]
    });
    assert!(v.is_valid(&valid_consistent));

    let mut equiv_subset = valid_equiv.clone();
    equiv_subset["key_coverage"] = json!("subset");
    assert!(!v.is_valid(&equiv_subset));

    let mut extra = valid_equiv;
    extra["extra"] = json!(1);
    assert!(!v.is_valid(&extra));
}

#[test]
fn generated_contract_assertions_pass_kumosql_check_with_zero_ties() {
    let fd_sql = "\
WITH _kumosql_base AS (
  SELECT *
  FROM `shop.orders`
)
SELECT
  `customer_id`,
  'multiple_dependent_values' AS violation_reason,
  COUNT(*) AS row_count
FROM _kumosql_base
WHERE `customer_id` IS NOT NULL
GROUP BY `customer_id`
HAVING (COUNT(DISTINCT `region`) > 1 OR (LOGICAL_OR(`region` IS NULL) AND COUNT(`region`) > 0))";

    let stand_in_sql = "\
WITH _kumosql_stand_in AS (
  SELECT
    *,
    TRUE AS _kumosql_present
  FROM `shop.orders_daily`
),
_kumosql_canonical AS (
  SELECT
    *,
    TRUE AS _kumosql_present
  FROM `shop.orders`
)
SELECT
  COALESCE(s.`order_id`, c.`order_id`) AS `order_id`,
  CASE
    WHEN s._kumosql_present IS NULL THEN 'missing_in_stand_in'
    WHEN c._kumosql_present IS NULL THEN 'missing_in_canonical'
    ELSE 'column_mismatch'
  END AS violation_reason
FROM _kumosql_stand_in AS s
FULL OUTER JOIN _kumosql_canonical AS c
  ON s.`order_id` IS NOT DISTINCT FROM c.`order_id`
WHERE s._kumosql_present IS NULL
  OR c._kumosql_present IS NULL
  OR (
    s.`revenue` IS DISTINCT FROM c.`revenue`
  )";

    for sql in [fd_sql, stand_in_sql] {
        let out = kumosql_cli::run(
            &kumosql_cli::Request::Check {
                sql: sql.to_owned(),
            },
            false,
        );
        assert_eq!(
            out.exit_code, 0,
            "stderr: {:?}\nstdout: {}",
            out.stderr, out.stdout
        );
        let doc: Value = serde_json::from_str(&out.stdout).unwrap();
        let ties = doc["ties"].as_array().unwrap_or(&Vec::new()).len();
        assert_eq!(ties, 0, "unexpected ties: {doc}");
    }
}

/// The extended stand-in shapes: the request schema and the Rust parser (through
/// `kumosql mcp call check_stand_ins`) accept and refuse the same documents.
#[test]
fn stand_in_schema_and_parser_agree_on_extended_shapes() {
    let (_, schema) = load_schema("crates/kumosql-api/schemas/v1/requests/stand-in.schema.json");
    let v = jsonschema::validator_for(&schema).unwrap();
    let base = |extra: Value| {
        let mut doc = json!({
            "schema": "kumosql/stand-in/v1",
            "id": "orders_v1",
            "stand_in": "shop.orders_v1",
            "canonical": "shop.orders",
            "mode": "consistent",
            "key_coverage": "exact",
            "keys": ["order_id"],
            "column_map": [{"stand_in": "amount", "canonical": "total_amount"}]
        });
        for (k, val) in extra.as_object().unwrap() {
            if val.is_null() {
                doc.as_object_mut().unwrap().remove(k);
            } else {
                doc[k] = val.clone();
            }
        }
        doc
    };
    let cases: Vec<(&str, Value, bool)> = vec![
        ("basic", base(json!({})), true),
        (
            "expression and renamed key",
            base(json!({
                "keys": [{"stand_in": "legacy_id", "canonical": "order_id"}, "region"],
                "column_map": [{"stand_in": "CAST(amount_text AS INT64)", "canonical": "total_amount"}]
            })),
            true,
        ),
        (
            "scopes",
            base(json!({
                "stand_in_scope": ["is_test = FALSE"],
                "canonical_scope": ["status = 'active'"]
            })),
            true,
        ),
        (
            "grouped canonical",
            base(json!({
                "grouped": true,
                "grouped_side": "canonical",
                "column_map": [{"stand_in": "amount", "canonical": "line_amount", "aggregate": "sum"}]
            })),
            true,
        ),
        (
            "pivot",
            base(json!({
                "column_map": null,
                "pivot": {
                    "attribute_column": "attribute",
                    "value_column": "value",
                    "attributes": [{"attribute": "tier", "canonical": "tier"}]
                }
            })),
            true,
        ),
        (
            "function",
            base(json!({
                "stand_in": "shop.region_of",
                "canonical": "shop.region_map",
                "keys": ["country"],
                "column_map": null,
                "stand_in_function": {"output": "region"}
            })),
            true,
        ),
        (
            "grouped without aggregate",
            base(json!({"grouped": true})),
            false,
        ),
        (
            "aggregate without grouping",
            base(json!({
                "column_map": [{"stand_in": "amount", "canonical": "total_amount", "aggregate": "max"}]
            })),
            false,
        ),
        (
            "grouped_side without grouped",
            base(json!({"grouped_side": "canonical"})),
            false,
        ),
        (
            "no mapping at all",
            base(json!({"column_map": null})),
            false,
        ),
        (
            "function with a column_map",
            base(json!({"stand_in_function": {"output": "region"}})),
            false,
        ),
        (
            "function with a stand-in scope",
            base(json!({
                "column_map": null,
                "stand_in_scope": ["x = 1"],
                "stand_in_function": {"output": "region"}
            })),
            false,
        ),
        (
            "unknown aggregate",
            base(json!({
                "grouped": true,
                "column_map": [{"stand_in": "amount", "canonical": "total_amount", "aggregate": "median"}]
            })),
            false,
        ),
    ];
    for (name, doc, valid) in &cases {
        assert_eq!(v.is_valid(doc), *valid, "schema: {name}");
    }

    let docs: Vec<Value> = cases.iter().map(|(_, doc, _)| doc.clone()).collect();
    let args = json!({"text": Value::Array(docs).to_string(), "source": "contracts.json"});
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("stand-in-shapes-arguments.json");
    std::fs::write(&path, args.to_string()).unwrap();
    let project = workspace_root().join("crates/kumosql-cli/tests/fixtures/dataform");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_kumosql"))
        .args(["mcp", "call"])
        .arg(&project)
        .args(["check_stand_ins", "--arguments"])
        .arg(&path)
        .output()
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    assert!(output.status.success(), "{output:?}");
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    let result = &doc["result"];
    let refused: Vec<u64> = result["lists"]["errors"]["items"]
        .as_array()
        .or_else(|| result["errors"].as_array())
        .map(|items| items.iter().filter_map(|e| e["index"].as_u64()).collect())
        .unwrap_or_default();
    for (index, (name, _, valid)) in cases.iter().enumerate() {
        assert_eq!(
            !refused.contains(&(index as u64)),
            *valid,
            "parser: {name}: {result}"
        );
    }
}

#[test]
fn fd_contract_schema_and_parser_agree_on_extended_shapes() {
    let (_, schema) = load_schema("crates/kumosql-api/schemas/v1/requests/fd-contract.schema.json");
    let v = jsonschema::validator_for(&schema).unwrap();
    let base = |extra: Value| {
        let mut doc = json!({
            "schema": "kumosql/fd-contract/v1",
            "id": "customer_region",
            "table": "shop.customers",
            "kind": "entity",
            "determinant": ["customer_id"],
            "dependents": ["region"]
        });
        for (k, val) in extra.as_object().unwrap() {
            if val.is_null() {
                doc.as_object_mut().unwrap().remove(k);
            } else {
                doc[k] = val.clone();
            }
        }
        doc
    };
    let rollup = |rule: Value| {
        base(json!({
            "id": "customer_total",
            "table": "shop.customer_totals",
            "kind": "rollup",
            "dependents": ["total"],
            "source_table": "shop.orders",
            "rule": rule
        }))
    };
    let cases: Vec<(&str, Value, bool)> = vec![
        ("basic", base(json!({})), true),
        (
            "null semantics",
            base(json!({"dependent_null_semantics": {"region": "ignore_nulls"}})),
            true,
        ),
        (
            "aliases",
            base(
                json!({"aliases": {"region": ["cust_region", {"column": "region_code", "table": "shop.legacy_customers"}]}}),
            ),
            true,
        ),
        (
            "related owners",
            base(
                json!({"related_owners": ["shop.customer_profiles", {"table": "shop.customer_archive", "filter": "is_current", "check": false}]}),
            ),
            true,
        ),
        (
            "rollup from source",
            rollup(
                json!({"source_grain": ["order_id", "customer_id"], "method": "sum", "columns": {"total": "amount"}, "scope_filter": "status = 'paid'"}),
            ),
            true,
        ),
        (
            "latest from source",
            rollup(
                json!({"source_grain": ["order_id", "customer_id"], "method": "latest", "order_by": ["updated_at"], "columns": {"total": "amount"}}),
            ),
            true,
        ),
        (
            "predicate pick",
            base(json!({"kind": "pick", "pick_predicate": "is_primary"})),
            true,
        ),
        (
            "predicate pick from source",
            base(json!({
                "kind": "pick",
                "source_table": "shop.addresses",
                "rule": {"source_grain": ["address_id", "customer_id"]},
                "pick_predicate": "is_primary"
            })),
            true,
        ),
        (
            "source without rule",
            base(json!({"kind": "rollup", "source_table": "shop.orders"})),
            false,
        ),
        (
            "rule without source",
            base(
                json!({"kind": "rollup", "rule": {"source_grain": ["customer_id"], "method": "sum"}}),
            ),
            false,
        ),
        (
            "unknown null semantics",
            base(json!({"dependent_null_semantics": {"region": "maybe"}})),
            false,
        ),
        (
            "predicate on an entity",
            base(json!({"pick_predicate": "is_primary"})),
            false,
        ),
        (
            "source on an entity",
            base(json!({"source_table": "shop.orders", "rule": {"source_grain": ["customer_id"]}})),
            false,
        ),
        (
            "unknown rule member",
            rollup(
                json!({"source_grain": ["order_id", "customer_id"], "method": "sum", "weight": 2}),
            ),
            false,
        ),
        (
            "unknown method",
            rollup(json!({"source_grain": ["order_id", "customer_id"], "method": "median"})),
            false,
        ),
        (
            "pick without tie_breaker or predicate",
            base(json!({"kind": "pick"})),
            false,
        ),
    ];
    for (name, doc, valid) in &cases {
        assert_eq!(v.is_valid(doc), *valid, "schema: {name}");
    }

    let docs: Vec<Value> = cases.iter().map(|(_, doc, _)| doc.clone()).collect();
    let args = json!({
        "text": Value::Array(docs).to_string(),
        "source": "contracts.json",
        "max_bytes": 500000
    });
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fd-shapes-arguments.json");
    std::fs::write(&path, args.to_string()).unwrap();
    let project = workspace_root().join("crates/kumosql-cli/tests/fixtures/dataform");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_kumosql"))
        .args(["mcp", "call"])
        .arg(&project)
        .args(["check_fd_contracts", "--arguments"])
        .arg(&path)
        .output()
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    assert!(output.status.success(), "{output:?}");
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    let result = &doc["result"];
    let items = result["lists"]["results"]["items"]
        .as_array()
        .or_else(|| result["results"].as_array())
        .unwrap_or_else(|| panic!("no results: {result}"));
    assert_eq!(items.len(), cases.len(), "{result}");
    for (item, (name, _, valid)) in items.iter().zip(&cases) {
        assert_eq!(item["valid"], json!(*valid), "parser: {name}: {item}");
    }
}
