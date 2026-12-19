//! YAML manifest reader/writer, format auto-detection, parity with JSON validation, and
//! non-leaking error handling.

use kumosql_contracts::{Contract, ContractSet, MANIFEST_SCHEMA, MAX_MANIFEST_BYTES};
use kumosql_facts::{col, lit, Fact, Matching, Observation, Population, Predicate, Timestamp};
use serde_json::json;

fn active() -> Predicate {
    Predicate::eq(col("status"), lit("active"))
}

/// One contract of every supported kind with scopes, composite keys, and evidence.
fn rich(source: &str) -> ContractSet {
    let mut set = ContractSet::named(source);
    let unique = Fact::unique("sales.orders")
        .columns(["tenant_id", "order_id"])
        .filter(active())
        .build()
        .unwrap();
    set.add(
        Contract::declared(unique.clone())
            .label("orders_key")
            .expiring_at(Timestamp::from_unix_seconds(1_900_000_000))
            .observed(
                Observation::passed(unique.id(), Timestamp::from_unix_seconds(1_700_000_000))
                    .on_snapshot("snap-1")
                    .with_population(Population::NonEmpty),
            ),
    )
    .unwrap();
    set.add(Contract::declared(
        Fact::not_null("sales.orders", "customer_id")
            .build()
            .unwrap(),
    ))
    .unwrap();
    set.add(
        Contract::asserted(
            Fact::inclusion("sales.orders", ["tenant_id", "customer_id"])
                .references("sales.customers", ["tenant_id", "id"])
                .child_filter(Predicate::is_not_null(col("customer_id")))
                .parent_filter(active())
                .matching(Matching::NullSafe)
                .bag()
                .build()
                .unwrap(),
        )
        .label("orders_customers"),
    )
    .unwrap();
    set.add(Contract::declared(
        Fact::functional_dependency("sales.customers", ["id"], ["region", "segment"])
            .filter(active())
            .determinant_matching(Matching::Sql)
            .build()
            .unwrap(),
    ))
    .unwrap();
    set.add(Contract::hypothesis(
        Fact::row_predicate(
            "sales.orders",
            Predicate::ge(col("amount"), lit(0))
                .and(Predicate::in_list(col("status"), ["open", "paid"])),
        )
        .filter(Predicate::not_distinct(col("region"), lit("eu")))
        .unknown_permitted()
        .build()
        .unwrap(),
    ))
    .unwrap();
    set.add(Contract::warehouse_enforced(
        Fact::not_null("sales.customers", "id").build().unwrap(),
    ))
    .unwrap();
    set.add(
        Contract::declared(
            Fact::custom("acme/monotone")
                .scope(kumosql_facts::Scope::filtered("sales.events", active()))
                .parameters(json!({"column": "seq", "strict": true, "tag": "true", "code": "123"}))
                .build()
                .unwrap(),
        )
        .disabled(),
    )
    .unwrap();
    set
}

#[test]
fn all_fact_kinds_round_trip_through_yaml_and_match_json() {
    let set = rich("contracts.yaml");
    let yaml = set.to_yaml().unwrap();
    let back = ContractSet::from_yaml_named("contracts.yaml", &yaml).unwrap();
    assert_eq!(back, set, "{yaml}");
    assert_eq!(back.to_yaml().unwrap(), yaml, "writing YAML is stable");

    // Cross-format round-trip preserves exact equality.
    let from_json_text = set.to_json().unwrap();
    let cross_a = ContractSet::from_yaml_named("contracts.yaml", &from_json_text).unwrap();
    assert_eq!(cross_a, set);
    let cross_b = ContractSet::from_json_named("contracts.yaml", &yaml);
    assert!(cross_b.is_err(), "JSON reader must not accept YAML");
}

#[test]
fn yaml_comments_anchors_and_doc_marker_are_supported() {
    let text = r#"---
# Warehouse contract manifest for sales tables
schema: kumosql/contracts/v1
contracts:
  - id: orders_pk # primary key uniqueness
    origin: &decl declared
    fact:
      kind: unique
      relation: sales.orders
      columns: [order_id]
  - id: orders_customer_nn
    origin: *decl
    fact:
      kind: not_null
      relation: sales.orders
      column: customer_id
  - id: orders_status_active
    fact:
      kind: row_predicate
      relation: sales.orders
      predicate:
        op: compare
        cmp: eq
        left:
          term: column
          name: status
        right:
          term: value
          value:
            type: str
            value: "yes"
"#;
    let set = ContractSet::from_yaml(text).unwrap();
    assert_eq!(set.contracts().len(), 3);
    assert_eq!(set.contracts()[0].label.as_deref(), Some("orders_pk"));
    assert_eq!(
        set.contracts()[1].label.as_deref(),
        Some("orders_customer_nn")
    );
    assert_eq!(set.contracts()[1].origin, set.contracts()[0].origin);
}

#[test]
fn strict_validation_and_error_paths_match_json() {
    let cases = [
        (
            "contracts: []\nextra: 1\n",
            r#"{"contracts":[],"extra":1}"#,
            "extra",
        ),
        (
            "contracts:\n  - orgin: declared\n    fact:\n      kind: not_null\n      relation: t\n      column: a\n",
            r#"{"contracts":[{"orgin":"declared","fact":{"kind":"not_null","relation":"t","column":"a"}}]}"#,
            "contracts[0].orgin",
        ),
        (
            "contracts:\n  - fact:\n      kind: unique\n      relation: t\n      colums: [a]\n      columns: [a]\n",
            r#"{"contracts":[{"fact":{"kind":"unique","relation":"t","colums":["a"],"columns":["a"]}}]}"#,
            "contracts[0].fact.colums",
        ),
        (
            "contracts:\n  - fact:\n      kind: inclusion\n      child:\n        relation: c\n        columns: [x]\n        extra: 1\n      parent:\n        relation: p\n        columns: [y]\n",
            r#"{"contracts":[{"fact":{"kind":"inclusion","child":{"relation":"c","columns":["x"],"extra":1},"parent":{"relation":"p","columns":["y"]}}}]}"#,
            "contracts[0].fact.child.extra",
        ),
        (
            "contracts:\n  - observations:\n      - result: passed\n        observed_at: 1\n        when: 2\n    fact:\n      kind: not_null\n      relation: t\n      column: a\n",
            r#"{"contracts":[{"observations":[{"result":"passed","observed_at":1,"when":2}],"fact":{"kind":"not_null","relation":"t","column":"a"}}]}"#,
            "contracts[0].observations[0].when",
        ),
        (
            "schema: kumosql/contracts/v2\ncontracts: []\n",
            r#"{"schema":"kumosql/contracts/v2","contracts":[]}"#,
            "schema",
        ),
        (
            "contracts:\n  - id: dup\n    fact:\n      kind: not_null\n      relation: t\n      column: a\n  - id: dup\n    fact:\n      kind: not_null\n      relation: t\n      column: b\n",
            r#"{"contracts":[{"id":"dup","fact":{"kind":"not_null","relation":"t","column":"a"}},{"id":"dup","fact":{"kind":"not_null","relation":"t","column":"b"}}]}"#,
            "contracts[1]",
        ),
        (
            "contracts:\n  - fact:\n      kind: not_null\n      relation: t\n      column: a\n      where:\n        op: is_null\n        term:\n          term: column\n          name: a\n        negate: true\n",
            r#"{"contracts":[{"fact":{"kind":"not_null","relation":"t","column":"a","where":{"op":"is_null","term":{"term":"column","name":"a"},"negate":true}}}]}"#,
            "contracts[0].fact.where",
        ),
    ];

    for (yaml, json, expected_path) in cases {
        let ye = ContractSet::from_yaml(yaml).expect_err(yaml);
        let je = ContractSet::from_json(json).expect_err(json);
        assert_eq!(ye.path, expected_path, "yaml error: {ye}");
        assert_eq!(
            ye, je,
            "yaml and json errors must match for {expected_path}"
        );
    }
}

#[test]
fn yaml_nulls_numbers_booleans_and_quirks() {
    // Null/tilde/empty optional values are refused strictly, matching JSON `null`.
    for val in ["null", "~", ""] {
        let text = format!(
            "contracts:\n  - id: {val}\n    fact:\n      kind: not_null\n      relation: t\n      column: a\n"
        );
        let e = ContractSet::from_yaml(&text).expect_err(&text);
        assert_eq!(e.path, "contracts[0].id", "{e}");
    }

    // Wrong scalar types (float for timestamp, string for bool).
    let float_ts = "contracts:\n  - expires_at: 1.5\n    fact:\n      kind: not_null\n      relation: t\n      column: a\n";
    assert_eq!(
        ContractSet::from_yaml(float_ts).unwrap_err().path,
        "contracts[0].expires_at"
    );
    let str_bool = "contracts:\n  - disabled: \"true\"\n    fact:\n      kind: not_null\n      relation: t\n      column: a\n";
    assert_eq!(
        ContractSet::from_yaml(str_bool).unwrap_err().path,
        "contracts[0].disabled"
    );
    // YAML 1.2 treats `yes` as a string, not a bool.
    let yes_bool = "contracts:\n  - disabled: yes\n    fact:\n      kind: not_null\n      relation: t\n      column: a\n";
    assert_eq!(
        ContractSet::from_yaml(yes_bool).unwrap_err().path,
        "contracts[0].disabled"
    );

    // Non-string keys, NaN, multiple documents, empty, and comment-only YAML are rejected cleanly.
    let non_str_key = "1: foo\ncontracts: []\n";
    assert!(ContractSet::from_yaml(non_str_key).is_err());

    let nan_val = "contracts:\n  - expires_at: .nan\n    fact:\n      kind: not_null\n      relation: t\n      column: a\n";
    assert!(ContractSet::from_yaml(nan_val).is_err());

    let multi_doc = "---\ncontracts: []\n---\ncontracts: []\n";
    let e = ContractSet::from_yaml(multi_doc).unwrap_err();
    assert_eq!(e.path, "$");
    assert!(e.message.contains("multiple YAML documents"), "{e}");

    assert!(ContractSet::from_yaml("").is_err());
    assert!(ContractSet::from_yaml("   \n\t\n").is_err());
    assert_eq!(
        ContractSet::from_yaml("# comment only\n").unwrap_err().path,
        "$"
    );
}

#[test]
fn from_str_auto_detects_format_without_hiding_json_errors() {
    let set = rich("manifest");
    let json = set.to_json().unwrap();
    let yaml = set.to_yaml().unwrap();

    assert_eq!(
        ContractSet::from_str_auto_named("manifest", &json).unwrap(),
        set
    );
    assert_eq!(
        ContractSet::from_str_auto_named("manifest", &yaml).unwrap(),
        set
    );
    // UTF-8 BOM + whitespace before JSON.
    let bom_json = format!("\u{feff}  \n{json}");
    assert_eq!(
        ContractSet::from_str_auto_named("manifest", &bom_json).unwrap(),
        set
    );

    // `.yaml` / `.yml` allow flow-style YAML that starts with `{`.
    let flow_yaml = format!("{{schema: {MANIFEST_SCHEMA}, contracts: []}}");
    assert!(ContractSet::from_str_auto_named("m.yaml", &flow_yaml).is_ok());
    assert!(ContractSet::from_str_auto_named("m.yml", &flow_yaml).is_ok());

    // `.json` rejects YAML instead of masking the JSON syntax error.
    let e = ContractSet::from_str_auto_named("m.json", "contracts: []\n").unwrap_err();
    assert!(e.message.contains("not valid JSON"), "{e}");

    // Broken input starting with `{` is reported as invalid JSON, not YAML.
    let e = ContractSet::from_str_auto("{\"contracts\": [").unwrap_err();
    assert!(e.message.contains("not valid JSON"), "{e}");
    let e = ContractSet::from_str_auto("[\n  not_json").unwrap_err();
    assert!(e.message.contains("not valid JSON"), "{e}");
}

#[test]
fn yaml_and_auto_enforce_size_limit_before_parsing() {
    let big = " ".repeat(MAX_MANIFEST_BYTES + 1);
    for e in [
        ContractSet::from_yaml(&big).unwrap_err(),
        ContractSet::from_yaml_named("m.yaml", &big).unwrap_err(),
        ContractSet::from_str_auto(&big).unwrap_err(),
        ContractSet::from_str_auto_named("m.yaml", &big).unwrap_err(),
    ] {
        assert_eq!(e.path, "$");
        assert!(e.message.contains("longer than"), "{e}");
    }
}

#[test]
fn yaml_errors_never_repeat_literal_values() {
    let secret = "s3cr3t-value-789";
    let texts = [
        format!("contracts:\n  - origin: {secret}\n    fact:\n      kind: not_null\n      relation: t\n      column: a\n"),
        format!("contracts:\n  - fact:\n      kind: not_null\n      relation: {secret}\n      column: 1\n"),
        format!("contracts:\n  - fact: \"{secret}\" [unclosed"),
        format!("contracts:\n  - fact:\n      kind: not_null\n      relation: t\n      column: a\n      where:\n        op: compare\n        cmp: eq\n        left: {{term: column, name: a}}\n        right: {{term: value, value: {{type: str, value: {secret}}}}}\n        extra: {secret}\n"),
        format!("{secret}: 1\n---\n{secret}: 2\n"),
        format!("1: {secret}\n"),
    ];
    for text in texts {
        let e = ContractSet::from_yaml(&text).expect_err(&text);
        assert!(!e.to_string().contains(secret), "{e}");
    }
}
