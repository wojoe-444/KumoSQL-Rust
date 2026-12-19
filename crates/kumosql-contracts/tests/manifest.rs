//! The manifest reader and writer: round trips of scoped composite facts, and manifests that
//! must be refused with a precise error.

use kumosql_contracts::{
    Authorization, Contract, ContractError, ContractSet, Target, MANIFEST_SCHEMA,
};
use kumosql_facts::{
    col, lit, Enforcement, Fact, Matching, Observation, Origin, Population, Predicate, Timestamp,
};
use serde_json::{json, Value};

fn active() -> Predicate {
    Predicate::eq(col("status"), lit("active"))
}

/// One contract of every kind, with scopes, composite keys and evidence.
fn rich() -> ContractSet {
    let mut set = ContractSet::named("kumosql.facts.json");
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
                .parameters(json!({"column": "seq", "strict": true}))
                .build()
                .unwrap(),
        )
        .disabled(),
    )
    .unwrap();
    set
}

#[test]
fn scoped_composite_facts_round_trip_through_the_manifest() {
    let set = rich();
    let text = set.to_json().unwrap();
    let back = ContractSet::from_json_named("kumosql.facts.json", &text).unwrap();
    assert_eq!(back, set, "{text}");
    assert_eq!(back.to_json().unwrap(), text, "writing is stable");
    // the shared representation: every contract is a given fact with its own evidence
    assert_eq!(back.graph().len(), set.contracts().len());
    for c in back.contracts() {
        let id = c.fact.id();
        assert!(back.graph().is_given(&id));
        assert!(!back.evidence().records(&id).is_empty());
    }
    // scoped composite facts keep both sides' scopes and aligned columns
    let inclusion = back
        .contracts()
        .iter()
        .find_map(|c| match &c.fact {
            Fact::Inclusion(i) => Some(i),
            _ => None,
        })
        .unwrap();
    assert!(!inclusion.child.filter.is_always());
    assert!(!inclusion.parent.filter.is_always());
    assert_eq!(inclusion.child_columns.len(), 2);
    assert_eq!(inclusion.matching, Matching::NullSafe);
}

#[test]
fn evidence_survives_the_round_trip() {
    let back = ContractSet::from_json(&rich().to_json().unwrap()).unwrap();
    let key = back
        .contracts()
        .iter()
        .find(|c| c.label.as_deref() == Some("orders_key"))
        .unwrap();
    let records = back.evidence().records(&key.fact.id());
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].origin, Origin::Declared);
    assert_eq!(
        records[0].expires_at,
        Some(Timestamp::from_unix_seconds(1_900_000_000))
    );
    // the manifest's passing check is kept as a claim, not as evidence, until authorized
    assert!(records[0].observations.is_empty());
    assert_eq!(key.observations.len(), 1);
    assert_eq!(key.observations[0].checked, key.fact.id());
    assert_eq!(key.observations[0].population, Population::NonEmpty);
    let mut back = back;
    back.authorize(Authorization::none().trust_observations(
        Target::label("orders_key"),
        Timestamp::from_unix_seconds(1_700_000_001),
    ))
    .unwrap();
    let key = back
        .contracts()
        .iter()
        .find(|c| c.label.as_deref() == Some("orders_key"))
        .unwrap();
    let records = back.evidence().records(&key.fact.id());
    assert_eq!(records[0].observations.len(), 1);
    assert_eq!(records[0].observations[0].checked, key.fact.id());
    assert_eq!(records[0].observations[0].population, Population::NonEmpty);
    let enforced = back
        .contracts()
        .iter()
        .find(|c| c.origin == Origin::Warehouse)
        .unwrap();
    assert_eq!(enforced.enforcement, Enforcement::Enforced);
    assert!(back.contracts().iter().any(|c| c.disabled));
}

#[test]
fn a_minimal_manifest_means_what_the_builders_default_to() {
    let text = r#"{"contracts":[
        {"fact":{"kind":"unique","relation":"t","columns":["b","a"]}},
        {"fact":{"kind":"inclusion","child":{"relation":"c","columns":["x"]},"parent":{"relation":"p","columns":["y"]}}}
    ]}"#;
    let set = ContractSet::from_json_named("m.json", text).unwrap();
    let built = Fact::unique("t").columns(["a", "b"]).build().unwrap();
    assert_eq!(set.contracts()[0].fact, built);
    let inc = Fact::inclusion("c", ["x"])
        .references("p", ["y"])
        .build()
        .unwrap();
    assert_eq!(set.contracts()[1].fact, inc);
    // generated labels, declared and unenforced
    assert_eq!(set.contracts()[0].label.as_deref(), Some("m.json#0"));
    assert_eq!(set.contracts()[1].label.as_deref(), Some("m.json#1"));
    assert_eq!(set.contracts()[0].origin, Origin::Declared);
    assert_eq!(set.contracts()[0].enforcement, Enforcement::None);
}

#[test]
fn the_schema_word_may_be_omitted_but_not_changed() {
    assert!(ContractSet::from_json(r#"{"contracts":[]}"#).is_ok());
    let ok = format!(r#"{{"schema":"{MANIFEST_SCHEMA}","contracts":[]}}"#);
    assert!(ContractSet::from_json(&ok).is_ok());
    let err =
        ContractSet::from_json(r#"{"schema":"kumosql/contracts/v2","contracts":[]}"#).unwrap_err();
    assert_eq!(err.path, "schema");
    assert!(err.message.contains("unsupported schema"), "{err}");
}

fn contract(extra: Value) -> String {
    let mut c = json!({"fact": {"kind":"not_null","relation":"t","column":"a"}});
    for (k, v) in extra.as_object().unwrap() {
        c[k] = v.clone();
    }
    json!({"contracts": [c]}).to_string()
}

fn refused(text: &str) -> kumosql_contracts::ManifestError {
    ContractSet::from_json(text).expect_err(text)
}

#[test]
fn unknown_and_misplaced_fields_are_refused_with_their_place() {
    let e = refused(r#"{"contracts":[],"extra":1}"#);
    assert_eq!(
        (e.path.as_str(), e.message.contains("unknown field")),
        ("extra", true)
    );
    let e = refused(&contract(json!({"orgin": "declared"})));
    assert_eq!(e.path, "contracts[0].orgin", "{e}");
    let e = refused(
        r#"{"contracts":[{"fact":{"kind":"unique","relation":"t","colums":["a"],"columns":["a"]}}]}"#,
    );
    assert_eq!(e.path, "contracts[0].fact.colums", "{e}");
    // a field of another kind is unknown here
    let e = refused(
        r#"{"contracts":[{"fact":{"kind":"not_null","relation":"t","column":"a","matching":"sql"}}]}"#,
    );
    assert_eq!(e.path, "contracts[0].fact.matching", "{e}");
    let e = refused(
        r#"{"contracts":[{"fact":{"kind":"inclusion","child":{"relation":"c","columns":["x"],"extra":1},"parent":{"relation":"p","columns":["y"]}}}]}"#,
    );
    assert_eq!(e.path, "contracts[0].fact.child.extra", "{e}");
    let e = refused(&contract(
        json!({"observations":[{"result":"passed","observed_at":1,"when":2}]}),
    ));
    assert_eq!(e.path, "contracts[0].observations[0].when", "{e}");
}

#[test]
fn bad_types_words_and_shapes_are_refused() {
    let e = refused("[]");
    assert_eq!(e.path, "$");
    let e = refused(r#"{}"#);
    assert_eq!(e.path, "contracts");
    let e = refused(r#"{"contracts":{}}"#);
    assert!(e.message.contains("array"));
    let e = refused(&contract(json!({"origin": "trusted"})));
    assert_eq!(e.path, "contracts[0].origin");
    assert!(e.message.contains("declared"), "{e}");
    let e = refused(&contract(json!({"disabled": "no"})));
    assert_eq!(e.path, "contracts[0].disabled");
    let e = refused(&contract(json!({"expires_at": "tomorrow"})));
    assert_eq!(e.path, "contracts[0].expires_at");
    let e = refused(r#"{"contracts":[{"fact":{"kind":"merge","relation":"t"}}]}"#);
    assert_eq!(e.path, "contracts[0].fact.kind");
    let e = refused(r#"{"contracts":[{}]}"#);
    assert_eq!(e.path, "contracts[0].fact");
    let e = refused(r#"{"contracts":[{"fact":{"kind":"unique","relation":"t"}}]}"#);
    assert_eq!(e.path, "contracts[0].fact.columns");
    let e = refused(r#"{"contracts":[{"fact":{"kind":"unique","relation":"t","columns":[1]}}]}"#);
    assert_eq!(e.path, "contracts[0].fact.columns[0]");
    let e = refused(
        r#"{"contracts":[{"fact":{"kind":"unique","relation":"t","columns":["a"],"matching":"fuzzy"}}]}"#,
    );
    assert_eq!(e.path, "contracts[0].fact.matching");
    let e = refused(&contract(
        json!({"observations":[{"result":"great","observed_at":1}]}),
    ));
    assert_eq!(e.path, "contracts[0].observations[0].result");
    let e = refused(&contract(json!({"observations":[{"result":"passed"}]})));
    assert_eq!(e.path, "contracts[0].observations[0].observed_at");
    let e = refused(&contract(
        json!({"observations":[{"result":"passed","observed_at":1,"checked":"nope"}]}),
    ));
    assert_eq!(e.path, "contracts[0].observations[0].checked");
}

#[test]
fn ill_formed_facts_are_refused_by_the_fact_rules() {
    // arity mismatch, empty key, trivial dependency, empty IN list, empty relation name
    let cases = [
        r#"{"kind":"inclusion","child":{"relation":"c","columns":["x","z"]},"parent":{"relation":"p","columns":["y"]}}"#,
        r#"{"kind":"unique","relation":"t","columns":[]}"#,
        r#"{"kind":"unique","relation":"t","columns":["a","a"]}"#,
        r#"{"kind":"functional_dependency","relation":"t","determinant":["a"],"dependent":["a"]}"#,
        r#"{"kind":"not_null","relation":"","column":"a"}"#,
        r#"{"kind":"not_null","relation":"t","column":"a","where":{"op":"in","term":{"term":"column","name":"s"},"values":[]}}"#,
    ];
    for fact in cases {
        let text = format!(r#"{{"contracts":[{{"fact":{fact}}}]}}"#);
        let e = refused(&text);
        assert!(e.path.starts_with("contracts[0]"), "{fact}: {e}");
    }
}

#[test]
fn a_predicate_that_does_not_read_back_exactly_is_refused() {
    let ok = json!({"op":"is_null","term":{"term":"column","name":"a"}});
    let with = |p: Value| {
        json!({"contracts":[{"fact":{"kind":"not_null","relation":"t","column":"a","where":p}}]})
            .to_string()
    };
    assert!(ContractSet::from_json(&with(ok.clone())).is_ok());
    // a misspelled or stale key serde would ignore
    let mut extra = ok.clone();
    extra["negate"] = json!(true);
    let e = refused(&with(extra));
    assert_eq!(e.path, "contracts[0].fact.where");
    assert!(e.message.contains("unknown field"), "{e}");
    let e = refused(&with(json!({"op":"nope"})));
    assert_eq!(e.path, "contracts[0].fact.where");
    let e = refused(&with(json!({"op":"compare","cmp":"eq","left":1,"right":2})));
    assert_eq!(e.path, "contracts[0].fact.where");
}

#[test]
fn labels_are_unique_and_clean() {
    let two = json!({"contracts":[
        {"id":"x","fact":{"kind":"not_null","relation":"t","column":"a"}},
        {"id":"x","fact":{"kind":"not_null","relation":"t","column":"b"}}
    ]})
    .to_string();
    let e = refused(&two);
    assert_eq!(e.path, "contracts[1]");
    assert!(e.message.contains("used twice"), "{e}");
    let e = refused(&contract(json!({"id": ""})));
    assert_eq!(e.path, "contracts[0]");
    let e = refused(&contract(json!({"id": "a\nb"})));
    assert!(e.message.contains("control characters"), "{e}");
    // a generated label never collides with an explicit one
    let mut set = ContractSet::named("s");
    set.add(Contract::declared(Fact::not_null("t", "a").build().unwrap()).label("s#1"))
        .unwrap();
    let generated = set
        .add(Contract::declared(
            Fact::not_null("t", "b").build().unwrap(),
        ))
        .unwrap();
    assert_eq!(generated, "s#2");
}

#[test]
fn enforcement_is_only_the_warehouses_to_state() {
    for origin in ["declared", "asserted", "hypothesis"] {
        let e = refused(&contract(
            json!({"origin": origin, "enforcement": "enforced"}),
        ));
        assert_eq!(e.path, "contracts[0]");
        assert!(e.message.contains("warehouse"), "{e}");
    }
    assert!(ContractSet::from_json(&contract(
        json!({"origin": "warehouse", "enforcement": "enforced"})
    ))
    .is_ok());
    let mut set = ContractSet::new();
    let bad = Contract::declared(Fact::not_null("t", "a").build().unwrap());
    let mut bad = bad;
    bad.enforcement = Enforcement::Enforced;
    assert_eq!(
        set.add(bad).unwrap_err(),
        ContractError::EnforcementWithoutWarehouse
    );
    assert!(
        set.contracts().is_empty(),
        "a refused contract leaves nothing behind"
    );
    assert!(set.graph().is_empty() && set.evidence().is_empty());
}

#[test]
fn errors_never_repeat_a_literal_value_of_the_file() {
    let secret = "s3cr3t-value-123";
    let texts = [
        // a literal in a bad predicate, an unknown word, a wrong type, broken JSON
        json!({"contracts":[{"fact":{"kind":"not_null","relation":"t","column":"a","where":
            {"op":"compare","cmp":"eq","left":{"term":"column","name":"a"},"right":{"term":"value","value":{"type":"str","value":secret}},"extra":secret}}}]}).to_string(),
        json!({"contracts":[{"origin": secret, "fact":{"kind":"not_null","relation":"t","column":"a"}}]}).to_string(),
        json!({"contracts":[{"fact":{"kind":"not_null","relation":secret,"column":1}}]}).to_string(),
        format!(r#"{{"contracts":[{{"fact":"{secret}" garbage"#),
        json!({"contracts":[{"fact":{"kind":"not_null","relation":"t","column":"a","where":
            {"op":"in","term":{"term":"column","name":"a"},"values":[{"type":"str","value":secret},{"type":"int","value":"x"}]}}}]}).to_string(),
    ];
    for text in texts {
        let e = ContractSet::from_json(&text).expect_err(&text);
        assert!(!e.to_string().contains(secret), "{e}");
    }
}

#[test]
fn oversized_input_is_refused_before_parsing() {
    let big = " ".repeat(kumosql_contracts::MAX_MANIFEST_BYTES + 1);
    let e = ContractSet::from_json(&big).unwrap_err();
    assert_eq!(e.path, "$");
    assert!(e.message.contains("longer than"));
}

#[test]
fn disabling_a_label_is_reflected_in_the_evidence() {
    let mut set = rich();
    assert!(set.disable("orders_key"));
    assert!(!set.disable("no_such_label"));
    let key = set
        .contracts()
        .iter()
        .find(|c| c.label.as_deref() == Some("orders_key"))
        .unwrap();
    assert!(key.disabled);
    assert!(set.evidence().records(&key.fact.id())[0].disabled);
    // and the manifest remembers it
    let back = ContractSet::from_json(&set.to_json().unwrap()).unwrap();
    assert!(back
        .contracts()
        .iter()
        .any(|c| c.label.as_deref() == Some("orders_key") && c.disabled));
}

// ------------------------------------------------------------------------------- YAML

use kumosql_contracts::ManifestFormat;

fn refused_yaml(text: &str) -> kumosql_contracts::ManifestError {
    ContractSet::from_yaml(text).expect_err(text)
}

#[test]
fn every_kind_round_trips_through_yaml() {
    let set = rich();
    let text = set.to_yaml().unwrap();
    let back = ContractSet::from_yaml_named("kumosql.facts.json", &text).unwrap();
    assert_eq!(back, set, "{text}");
    assert_eq!(back.to_yaml().unwrap(), text, "writing is stable");
    // the YAML and JSON forms are one document
    let from_json = ContractSet::from_json_named("kumosql.facts.json", &set.to_json().unwrap());
    assert_eq!(from_json.unwrap(), back);
    assert_eq!(
        set.to_manifest(ManifestFormat::Yaml).unwrap(),
        text,
        "to_manifest(Yaml) is to_yaml"
    );
    assert_eq!(
        set.to_manifest(ManifestFormat::Json).unwrap(),
        set.to_json().unwrap()
    );
}

#[test]
fn strings_that_look_like_other_yaml_round_trip_as_strings() {
    let tricky = [
        "true",
        "no",
        "yes",
        "on",
        "~",
        "null",
        "123",
        "-7",
        "1e3",
        "0x10",
        "0o17",
        ".inf",
        ".nan",
        "a & b",
        "&anchor",
        "*alias",
        "- dash",
        "key: value",
        "#hash",
        "a #b",
        "!tag",
        "'quoted'",
        "\"dq\"",
        " lead",
        "trail ",
        "{x}",
        "[y]",
        "|",
        ">",
        "%",
        "@",
        "`tick`",
        "ünïcødé",
        "",
    ];
    let mut set = ContractSet::new();
    for (i, word) in tricky.iter().enumerate() {
        let fact = Fact::custom("acme/check")
            .scope(kumosql_facts::Scope::filtered(
                format!("ds.t{i}"),
                Predicate::eq(col("c"), lit(*word)),
            ))
            .parameters(json!({
                "word": word,
                "list": [word, 1.5, -3, u64::MAX, null, true],
                "text": format!("line one\nline two {word}\n"),
            }))
            .build()
            .unwrap();
        let mut contract = Contract::declared(fact);
        if !word.is_empty() && !word.starts_with(' ') {
            contract = contract.label(format!("{word}"));
        }
        set.add(contract).unwrap();
    }
    let text = set.to_yaml().unwrap();
    let back = ContractSet::from_yaml(&text).unwrap();
    assert_eq!(back, set, "{text}");
    assert_eq!(back.to_yaml().unwrap(), text);
}

#[test]
fn a_hand_written_yaml_manifest_reads_like_its_json_twin() {
    let yaml = r#"
# contracts kept beside the models
schema: kumosql/contracts/v1
contracts:
  - id: customers_key
    origin: asserted
    enforcement: detective
    fact:
      kind: unique
      relation: sales.customers
      columns: [customer_id]
  - id: orders_reference_customers   # scoped parent
    fact:
      kind: inclusion
      child:
        relation: sales.orders
        columns:
          - customer_id
      parent:
        relation: sales.customers
        columns: [customer_id]
        where:
          op: compare
          cmp: eq
          left: {term: column, name: is_active}
          right: {term: value, value: {type: bool, value: true}}
  - fact:
      kind: custom
      name: acme/notes
      parameters:
        note: "rock & roll"   # an ampersand inside a scalar is text
        plain: salt & pepper
        size: 3
"#;
    let json = r#"{"schema":"kumosql/contracts/v1","contracts":[
        {"id":"customers_key","origin":"asserted","enforcement":"detective",
         "fact":{"kind":"unique","relation":"sales.customers","columns":["customer_id"]}},
        {"id":"orders_reference_customers","fact":{"kind":"inclusion",
          "child":{"relation":"sales.orders","columns":["customer_id"]},
          "parent":{"relation":"sales.customers","columns":["customer_id"],
            "where":{"op":"compare","cmp":"eq","left":{"term":"column","name":"is_active"},
                     "right":{"term":"value","value":{"type":"bool","value":true}}}}}},
        {"fact":{"kind":"custom","name":"acme/notes",
          "parameters":{"note":"rock & roll","plain":"salt & pepper","size":3}}}
    ]}"#;
    let from_yaml = ContractSet::from_yaml_named("m", yaml).unwrap();
    let from_json = ContractSet::from_json_named("m", json).unwrap();
    assert_eq!(from_yaml, from_json);
    assert_eq!(from_yaml.contracts()[2].label.as_deref(), Some("m#2"));
}

#[test]
fn the_format_is_picked_from_the_file_name_or_the_text() {
    let yaml = "contracts:\n  - fact: {kind: not_null, relation: t, column: a}\n";
    let json = r#"{"contracts":[{"fact":{"kind":"not_null","relation":"t","column":"a"}}]}"#;
    assert_eq!(
        ManifestFormat::from_source("dir/kumosql.facts.YML"),
        Some(ManifestFormat::Yaml)
    );
    assert_eq!(
        ManifestFormat::from_source("contracts.yaml"),
        Some(ManifestFormat::Yaml)
    );
    assert_eq!(
        ManifestFormat::from_source("contracts.Json"),
        Some(ManifestFormat::Json)
    );
    assert_eq!(ManifestFormat::from_source("contracts"), None);
    assert_eq!(
        ManifestFormat::detect("contracts", json),
        ManifestFormat::Json
    );
    assert_eq!(
        ManifestFormat::detect("contracts", &format!("\u{feff}  {json}")),
        ManifestFormat::Json
    );
    assert_eq!(
        ManifestFormat::detect("contracts", yaml),
        ManifestFormat::Yaml
    );
    let a = ContractSet::from_manifest_str("c.yml", yaml).unwrap();
    let b = ContractSet::from_manifest_str("c.yml", json).unwrap(); // JSON is YAML too
    let c = ContractSet::from_manifest_str("c.yml", yaml).unwrap();
    assert_eq!(a, b);
    assert_eq!(a, c);
    assert_eq!(a.contracts()[0].label.as_deref(), Some("c.yml#0"));
    // an extension wins over the text
    let e = ContractSet::from_manifest_str("c.json", yaml).unwrap_err();
    assert!(e.message.contains("not valid JSON"), "{e}");
    assert!(ContractSet::from_manifest_as(ManifestFormat::Yaml, "c", yaml).is_ok());
}

#[test]
fn the_yaml_reader_keeps_every_rule_of_the_json_reader() {
    let e = refused_yaml("contracts: []\nextra: 1\n");
    assert_eq!(e.path, "extra");
    assert!(e.message.contains("unknown field"), "{e}");
    let e = refused_yaml(
        "contracts:\n  - orgin: declared\n    fact: {kind: not_null, relation: t, column: a}\n",
    );
    assert_eq!(e.path, "contracts[0].orgin");
    let e = refused_yaml(
        "contracts:\n  - fact: {kind: not_null, relation: t, column: a}\n    origin: trusted\n",
    );
    assert_eq!(e.path, "contracts[0].origin");
    let e = refused_yaml(
        "contracts:\n  - id: 123\n    fact: {kind: not_null, relation: t, column: a}\n",
    );
    assert_eq!(e.path, "contracts[0].id");
    assert!(e.message.contains("string"), "{e}");
    let e = refused_yaml("contracts:\n  - fact: {kind: unique, relation: t, columns: [1]}\n");
    assert_eq!(e.path, "contracts[0].fact.columns[0]");
    let e = refused_yaml(
        "contracts:\n  - fact: {kind: not_null, relation: t, column: a}\n    disabled: yes\n",
    );
    assert_eq!(
        e.path, "contracts[0].disabled",
        "YAML 1.2: `yes` is a string"
    );
    let e = refused_yaml("schema: kumosql/contracts/v2\ncontracts: []\n");
    assert_eq!(e.path, "schema");
    let e = refused_yaml("contracts:\n");
    assert_eq!(e.path, "contracts");
    let e = refused_yaml("");
    assert_eq!(e.path, "$");
    let e = refused_yaml("- contracts\n");
    assert_eq!(e.path, "$");
    // duplicate ids
    let e = refused_yaml(
        "contracts:\n  - id: x\n    fact: {kind: not_null, relation: t, column: a}\n  - id: x\n    fact: {kind: not_null, relation: t, column: b}\n",
    );
    assert_eq!(e.path, "contracts[1]");
    assert!(e.message.contains("used twice"), "{e}");
    // a predicate key serde would ignore
    let e = refused_yaml(
        "contracts:\n  - fact:\n      kind: not_null\n      relation: t\n      column: a\n      where: {op: is_null, term: {term: column, name: a}, negate: true}\n",
    );
    assert_eq!(e.path, "contracts[0].fact.where");
    // enforcement only from the warehouse
    let e = refused_yaml("contracts:\n  - enforcement: enforced\n    fact: {kind: not_null, relation: t, column: a}\n");
    assert_eq!(e.path, "contracts[0]");
}

#[test]
fn what_only_yaml_can_say_is_refused() {
    let base = "contracts:\n  - fact: {kind: not_null, relation: t, column: a}\n";
    // duplicate mapping keys, at any depth
    let e = refused_yaml("contracts: []\ncontracts: []\n");
    assert!(e.message.contains("duplicate mapping key"), "{e}");
    let e =
        refused_yaml("contracts:\n  - fact: {kind: not_null, relation: t, column: a, column: b}\n");
    assert!(e.message.contains("duplicate mapping key"), "{e}");
    // anchors and aliases, merge keys included, used or not
    for text in [
        "contracts:\n  - &one\n    fact: {kind: not_null, relation: t, column: a}\n  - *one\n",
        "contracts:\n  - fact: &f {kind: not_null, relation: t, column: a}\n    id: a\n  - fact: *f\n    id: b\n",
        "contracts:\n  - fact: &f {kind: not_null, relation: t, column: a}\n",
        "contracts: &list []\n",
        "base: &b {kind: not_null, relation: t}\ncontracts:\n  - fact:\n      <<: *b\n      column: a\n",
        "contracts:\n  - fact: *nothing\n",
        "contracts: [ &x {fact: {kind: not_null, relation: t, column: a}} ]\n",
    ] {
        let e = refused_yaml(text);
        assert_eq!(e.path, "$", "{text}: {e}");
        assert!(e.message.contains("anchors and aliases"), "{text}: {e}");
    }
    // tags, non-string keys, non-finite numbers, two documents
    let e =
        refused_yaml("contracts:\n  - fact: !custom {kind: not_null, relation: t, column: a}\n");
    assert_eq!(e.path, "contracts[0].fact");
    assert!(e.message.contains("tags"), "{e}");
    let e =
        refused_yaml("contracts:\n  - fact: {kind: not_null, relation: t, column: a}\n    1: x\n");
    assert_eq!(e.path, "contracts[0]");
    assert!(e.message.contains("not a string"), "{e}");
    let e = refused_yaml(
        "contracts:\n  - fact: {kind: not_null, relation: t, column: a}\n    ? [x]\n    : y\n",
    );
    assert!(e.message.contains("not a string"), "{e}");
    let e = refused_yaml(
        "contracts:\n  - fact: {kind: custom, name: acme/x, parameters: {limit: .nan}}\n",
    );
    assert_eq!(e.path, "contracts[0].fact.parameters.limit");
    assert!(e.message.contains("finite"), "{e}");
    let e = refused_yaml(&format!("{base}---\n{base}"));
    assert!(e.message.contains("more than one YAML document"), "{e}");
    // broken text reports a line, not the text
    let e = refused_yaml("contracts:\n  - fact: {kind: not_null\n");
    assert_eq!(e.path, "$");
    assert!(e.message.contains("not valid YAML (line"), "{e}");
    // an ampersand inside text, a comment or a block scalar is not an anchor
    let ok = "contracts: # a & b\n  - fact:\n      kind: custom\n      name: acme/x\n      parameters:\n        a: 'x & y'\n        b: x&y\n        c: |\n          &not_an_anchor\n          *not_an_alias\n";
    let set = ContractSet::from_yaml(ok).unwrap();
    let Fact::Custom(c) = &set.contracts()[0].fact else {
        panic!("custom")
    };
    assert_eq!(c.parameters["c"], json!("&not_an_anchor\n*not_an_alias\n"));
    assert_eq!(c.parameters["b"], json!("x&y"));
}

#[test]
fn yaml_errors_never_repeat_a_literal_value_of_the_file() {
    let secret = "s3cr3t-value-123";
    let texts = [
        format!("contracts:\n  - origin: {secret}\n    fact: {{kind: not_null, relation: t, column: a}}\n"),
        format!("contracts:\n  - fact: {{kind: not_null, relation: {secret}, column: 1}}\n"),
        format!("contracts:\n  - fact: \"{secret}\" garbage: [\n"),
        format!("contracts: []\n{secret}: 1\n{secret}: 2\n"),
        format!("contracts:\n  - id: {secret}\n    fact: {{kind: not_null, relation: t, column: a}}\n  - id: {secret}\n    fact: {{kind: not_null, relation: t, column: b}}\n"),
        format!("contracts:\n  - fact: {{kind: not_null, relation: t, column: a, where: {{op: compare, cmp: eq, left: {{term: column, name: a}}, right: {{term: value, value: {{type: str, value: {secret}}}}}, extra: {secret}}}}}\n"),
        format!("contracts:\n  - fact: &{secret} {{kind: not_null, relation: t, column: a}}\n"),
        format!("contracts:\n  - fact: *{secret}\n"),
        format!("contracts:\n  - fact: !{secret} {{kind: not_null, relation: t, column: a}}\n"),
    ];
    for text in texts {
        let e = ContractSet::from_yaml(&text).expect_err(&text);
        assert!(!e.to_string().contains(secret), "{text}: {e}");
    }
}

#[test]
fn oversized_yaml_is_refused_before_parsing() {
    let big = "#".repeat(kumosql_contracts::MAX_MANIFEST_BYTES + 1);
    let e = ContractSet::from_yaml(&big).unwrap_err();
    assert_eq!(e.path, "$");
    assert!(e.message.contains("longer than"));
    let e = ContractSet::from_manifest_str("c.yaml", &big).unwrap_err();
    assert!(e.message.contains("longer than"));
}

#[test]
fn too_many_yaml_contracts_are_refused() {
    let mut text = String::from("contracts:\n");
    for _ in 0..=kumosql_contracts::MAX_CONTRACTS {
        text.push_str("  - {}\n");
    }
    let e = ContractSet::from_yaml(&text).unwrap_err();
    assert_eq!(e.path, "contracts");
    assert!(e.message.contains("more than"), "{e}");
}

#[test]
fn an_authorization_is_never_written_to_yaml() {
    let mut set = rich();
    let plain = set.to_yaml().unwrap();
    set.authorize(Authorization::none().trust_enforcement(Target::All))
        .unwrap();
    let text = set.to_yaml().unwrap();
    assert_eq!(text, plain, "the authorization is not part of the text");
    let back = ContractSet::from_yaml_named("kumosql.facts.json", &text).unwrap();
    assert_ne!(back, set, "a reload starts without the authorization");
    assert_eq!(back, rich());
}
