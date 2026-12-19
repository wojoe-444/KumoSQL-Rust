use kumosql_prover::*;

fn keyed() -> TableSchema {
    TableSchema::new(["id"])
        .with_types([("id", "INT64")])
        .with_not_null(["id"])
        .with_unique_key(["id"])
}

#[test]
fn distinct_requires_the_declared_relation() {
    let opts = ProveOptions::default()
        .with_schema(ProverSchema::new().with_table("sales.Customers", keyed()));
    for (path, expected) in [
        ("sales.Customers", true),
        ("sales.customers", false),
        ("other.sales.Customers", false),
    ] {
        let result = prove_equivalent(
            &format!("SELECT DISTINCT id FROM `{path}`"),
            &format!("SELECT ID FROM `{path}`"),
            &opts,
        );
        assert_eq!(
            result.status == EquivalenceStatus::Proven,
            expected,
            "{path}: {result:?}"
        );
    }
}

#[test]
fn fully_qualified_references_do_not_inherit_short_keys() {
    let schema = ProverSchema::new().with_table("sales.Customers", keyed());
    assert!(schema.table("other.sales.Customers").is_none());
}

#[test]
fn canonical_proofs_keep_case_without_schema() {
    let result = prove_equivalent(
        "SELECT id FROM sales.Customers",
        "SELECT id FROM sales.customers",
        &ProveOptions::default(),
    );
    assert_ne!(result.status, EquivalenceStatus::Proven, "{result:?}");
}

#[test]
fn exact_registration_wins_and_only_unique_abbreviations_resolve() {
    let mut schema = ProverSchema::new().with_table("p.sales.Customers", keyed());
    assert_eq!(
        schema.resolve_key("`sales`.`Customers`").as_deref(),
        Some("p.sales.Customers")
    );
    schema.add_table("q.sales.Customers", TableSchema::default());
    assert!(schema.resolve_key("sales.Customers").is_none());
    schema.add_table("sales.Customers", TableSchema::default());
    schema.add_table("sales.customers", keyed());
    assert!(schema
        .table("sales.Customers")
        .unwrap()
        .unique_keys
        .is_empty());
    assert_eq!(schema.table("sales.customers"), Some(&keyed()));
    assert_eq!(
        ProverSchema::from_json(&serde_json::to_string(&schema).unwrap()).unwrap(),
        schema
    );
}

#[test]
fn join_removal_and_limit_use_only_the_matching_key() {
    let schema = ProverSchema::new()
        .with_table("sales.Customers", keyed())
        .with_table("sales.Customers", TableSchema::new(["name"]))
        .with_table(
            "orders",
            TableSchema::new(["id"]).with_types([("id", "INT64")]),
        );
    let opts = ProveOptions::default().with_schema(schema.clone());
    for (path, expected) in [
        ("sales.Customers", true),
        ("sales.customers", false),
        ("other.sales.Customers", false),
    ] {
        let result = prove_equivalent(
            &format!("SELECT o.id FROM orders AS o LEFT JOIN `{path}` AS c ON o.id = C.ID"),
            "SELECT o.id FROM orders AS o",
            &opts,
        );
        assert_eq!(
            result.status == EquivalenceStatus::Proven,
            expected,
            "{path}: {result:?}"
        );
        let report = check_tie_determinism_with(
            &format!("SELECT id, name FROM `{path}` AS c ORDER BY id LIMIT 1"),
            &schema.tie_facts(),
        );
        assert_eq!(report.deterministic(), expected, "{path}: {report:?}");
    }
}

#[test]
fn inference_resolves_registered_names_not_query_suffixes() {
    let schema = ProverSchema::new()
        .with_table("p.sales.Customers", keyed())
        .with_table(
            "orders",
            keyed().with_foreign_key(["id"], "Customers", ["id"]),
        );
    let queries = [
        "orders",
        "Customers",
        "p.sales.Customers",
        "p.sales.customers",
        "other.sales.Customers",
    ]
    .map(|path| kumosql_sql::parse_query(&format!("SELECT id FROM `{path}`")).unwrap());
    let refs = queries.iter().collect::<Vec<_>>();
    let (specs, _) = search::infer_specs(&refs, Some(&schema)).unwrap();
    assert_eq!(specs.len(), 4);
    assert_eq!(specs[0].foreign_keys[0].parent, "p.sales.Customers");
    assert_eq!(specs[1].name, "p.sales.Customers");
    assert!(specs[2..].iter().all(|spec| spec.unique_keys.is_empty()));
    assert_eq!(search::infer_specs(&refs, None).unwrap().0.len(), 5);
    let mut db = Database::new();
    db.insert(
        "orders",
        Table {
            columns: vec!["id".into()],
            rows: vec![vec![Value::Int(1)]],
        },
    );
    assert!(search::satisfies(&db, &specs[..1]));
    db.insert(
        "p.sales.Customers",
        Table {
            columns: vec!["id".into()],
            rows: vec![],
        },
    );
    assert!(!search::satisfies(&db, &specs[..2]));
    assert!(db
        .lookup(&kumosql_sql::TableName::parse("Customers"))
        .is_some());
    assert!(db
        .lookup(&kumosql_sql::TableName::parse("customers"))
        .is_none());
    assert!(db
        .lookup(&kumosql_sql::TableName::parse("other.sales.orders"))
        .is_none());
}
