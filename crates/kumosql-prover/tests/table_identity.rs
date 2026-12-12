//! Table identity (#99, F-02 of the prover audit): a declared fact belongs to the table it was
//! declared for. BigQuery projects, datasets and tables are case-sensitive names, so a fact for
//! `sales.customers` must not be applied to `other-proj.sales.customers` or `sales.Customers`.
//! Column and alias spellings are a separate matter and stay case-insensitive.
//!
//! The key-removal tests share the same shape: the right side drops a join (or a `DISTINCT`) that only a declared
//! unique key makes redundant, so `Proven` here means "the prover used the key".

use kumosql_prover::*;

// Join elimination also requires a compatible comparison domain on both sides.
fn orders() -> TableSchema {
    TableSchema::new(["id", "cust"]).with_types([("id", "INT64"), ("cust", "INT64")])
}

fn customers() -> TableSchema {
    TableSchema::new(["id", "name"]).with_types([("id", "INT64"), ("name", "STRING")])
}

fn schema_for(name: &str) -> ProverSchema {
    ProverSchema::new()
        .with_table("sales.orders", orders())
        .with_table(
            name,
            customers().with_not_null(["id"]).with_unique_key(["id"]),
        )
}

fn options(schema: ProverSchema) -> ProveOptions {
    ProveOptions::default().with_schema(schema)
}

/// `LEFT JOIN` on the key of `customers` removed: needs `(id)` unique in that very table.
fn join_pair(orders: &str, customers: &str) -> (String, String) {
    (
        format!("SELECT o.id FROM {orders} AS o LEFT JOIN {customers} AS c ON o.cust = c.id"),
        format!("SELECT o.id FROM {orders} AS o"),
    )
}

/// `DISTINCT` over the key columns removed: needs `(id)` unique in the table read.
fn distinct_pair(customers: &str) -> (String, String) {
    (
        format!("SELECT DISTINCT id, name FROM {customers}"),
        format!("SELECT id, name FROM {customers}"),
    )
}

fn proven(schema: &ProverSchema, (a, b): &(String, String)) -> EquivalenceResult {
    prove_equivalent(a, b, &options(schema.clone()))
}

#[track_caller]
fn assert_uses_declared_key(r: &EquivalenceResult, key_text: &str) {
    assert_eq!(r.status, EquivalenceStatus::Proven, "{r:#?}");
    assert!(
        r.assumptions.iter().any(|a| a.contains(key_text)),
        "expected an assumption naming {key_text}: {:?}",
        r.assumptions
    );
}

#[track_caller]
fn assert_key_not_used(r: &EquivalenceResult, pair: &(String, String)) {
    assert_ne!(
        r.status,
        EquivalenceStatus::Proven,
        "a declared key was applied to a different table\n  {}\n  {}\n{r:#?}",
        pair.0,
        pair.1
    );
    assert!(
        !r.assumptions.iter().any(|a| a.contains("is unique in")),
        "{:?}",
        r.assumptions
    );
}

// ---------------------------------------------------------------- the reported bypasses

#[test]
fn dataset_table_key_does_not_apply_to_another_project() {
    let schema = schema_for("sales.customers");
    let pair = join_pair("`other-proj.sales.orders`", "`other-proj.sales.customers`");
    assert_key_not_used(&proven(&schema, &pair), &pair);
    let pair = join_pair("`p2.sales.orders`", "p2.sales.customers");
    assert_key_not_used(&proven(&schema, &pair), &pair);
}

#[test]
fn table_key_does_not_apply_to_another_letter_case() {
    let schema = schema_for("sales.customers");
    for spelling in [
        "sales.Customers",
        "sales.CUSTOMERS",
        "Sales.customers",
        "`sales.Customers`",
        "`Sales`.`customers`",
    ] {
        let pair = join_pair("sales.orders", spelling);
        assert_key_not_used(&proven(&schema, &pair), &pair);
    }
}

#[test]
fn distinct_removal_needs_the_same_table() {
    let schema = schema_for("sales.customers");
    for spelling in [
        "`other-proj.sales.customers`",
        "sales.Customers",
        "SALES.customers",
    ] {
        let pair = distinct_pair(spelling);
        assert_key_not_used(&proven(&schema, &pair), &pair);
    }
}

// ---------------------------------------------------------------- exact positives

#[test]
fn exact_dataset_qualified_name_uses_the_key() {
    let schema = schema_for("sales.customers");
    for spelling in [
        "sales.customers",
        "`sales.customers`",
        "`sales`.`customers`",
        "sales.`customers`",
    ] {
        let pair = join_pair("sales.orders", spelling);
        assert_uses_declared_key(&proven(&schema, &pair), "is unique in sales.customers");
        let pair = distinct_pair(spelling);
        assert_uses_declared_key(&proven(&schema, &pair), "is unique in sales.customers");
    }
}

#[test]
fn exact_project_qualified_name_uses_the_key() {
    let schema = schema_for("my-proj.sales.customers").with_table("my-proj.sales.orders", orders());
    for spelling in [
        "`my-proj.sales.customers`",
        "`my-proj`.sales.customers",
        "`my-proj`.`sales`.`customers`",
    ] {
        let pair = join_pair("`my-proj.sales.orders`", spelling);
        assert_uses_declared_key(
            &proven(&schema, &pair),
            "is unique in my-proj.sales.customers",
        );
    }
}

#[test]
fn project_qualified_declaration_stays_case_exact() {
    let schema = schema_for("my-proj.sales.customers");
    for spelling in [
        "`other-proj.sales.customers`",
        "`My-Proj.sales.customers`",
        "`my-proj.Sales.customers`",
        "`my-proj.sales.Customers`",
    ] {
        let pair = join_pair("sales.orders", spelling);
        assert_key_not_used(&proven(&schema, &pair), &pair);
    }
}

#[test]
fn a_shorter_spelling_may_name_the_one_registered_table() {
    // `sales.customers` is a suffix of the one registered table, and nothing else claims it
    let schema = schema_for("my-proj.sales.customers");
    let pair = join_pair("sales.orders", "sales.customers");
    assert_uses_declared_key(
        &proven(&schema, &pair),
        "is unique in my-proj.sales.customers",
    );
    // ... but not when the spelling disagrees in case, or names another project
    let pair = join_pair("sales.orders", "sales.Customers");
    assert_key_not_used(&proven(&schema, &pair), &pair);
}

// ---------------------------------------------------------------- ambiguity and conflicts

#[test]
fn ambiguous_suffixes_say_nothing() {
    let schema = ProverSchema::new()
        .with_table("p1.sales.orders", orders())
        .with_table("sales.orders", orders())
        .with_table("p1.sales.customers", customers().with_unique_key(["id"]))
        .with_table("p2.sales.customers", customers().with_unique_key(["id"]));
    for spelling in ["sales.customers", "customers"] {
        let pair = join_pair("sales.orders", spelling);
        assert_key_not_used(&proven(&schema, &pair), &pair);
    }
    let pair = join_pair("`p1.sales.orders`", "`p1.sales.customers`");
    assert_uses_declared_key(&proven(&schema, &pair), "is unique in p1.sales.customers");
}

#[test]
fn a_key_declared_for_one_of_two_conflicting_tables_stays_with_it() {
    // only the project-less table has the key; the project-qualified one has none
    let schema = ProverSchema::new()
        .with_table("sales.orders", orders())
        .with_table("sales.customers", customers().with_unique_key(["id"]))
        .with_table("p.sales.orders", orders())
        .with_table("p.sales.customers", customers());
    let pair = join_pair("sales.orders", "sales.customers");
    assert_uses_declared_key(&proven(&schema, &pair), "is unique in sales.customers");
    let pair = join_pair("`p.sales.orders`", "`p.sales.customers`");
    assert_key_not_used(&proven(&schema, &pair), &pair);
    // `customers` fits both registered names
    let pair = join_pair("sales.orders", "customers");
    assert_key_not_used(&proven(&schema, &pair), &pair);
}

#[test]
fn tables_differing_only_in_case_are_registered_apart() {
    let schema = ProverSchema::new()
        .with_table("sales.Customers", customers().with_unique_key(["id"]))
        .with_table("sales.customers", customers());
    assert_eq!(schema.tables.len(), 2);
    let schema = schema.with_table("sales.orders", orders());
    let pair = join_pair("sales.orders", "sales.Customers");
    assert_uses_declared_key(&proven(&schema, &pair), "is unique in sales.Customers");
    let pair = join_pair("sales.orders", "sales.customers");
    assert_key_not_used(&proven(&schema, &pair), &pair);
}

// ---------------------------------------------------------------- foreign-key endpoints

fn fk_schema(child: &str, parent: &str) -> ProverSchema {
    ProverSchema::new()
        .with_table(
            child,
            TableSchema::new(["id", "customer_id"])
                .with_types([("id", "INT64"), ("customer_id", "INT64")])
                .with_not_null(["id", "customer_id"])
                .with_unique_key(["id"])
                .with_foreign_key(["customer_id"], parent, ["id"]),
        )
        .with_table(
            parent,
            customers().with_not_null(["id"]).with_unique_key(["id"]),
        )
}

fn fk_pair(child: &str, parent: &str) -> (String, String) {
    (
        format!(
            "SELECT o.id, c.name FROM {child} AS o LEFT JOIN {parent} AS c ON o.customer_id = c.id"
        ),
        format!("SELECT o.id, c.name FROM {child} AS o JOIN {parent} AS c ON o.customer_id = c.id"),
    )
}

#[test]
fn foreign_key_rewrite_needs_both_endpoints() {
    let schema = fk_schema("sales.orders", "sales.customers");
    let pair = fk_pair("sales.orders", "sales.customers");
    let r = proven(&schema, &pair);
    assert_uses_declared_key(&r, "references sales.customers(id)");

    for (child, parent) in [
        // the parent spelled in another project, case or both
        ("sales.orders", "`other-proj.sales.customers`"),
        ("sales.orders", "sales.Customers"),
        // the child spelled in another project or case
        ("`other-proj.sales.orders`", "sales.customers"),
        ("sales.Orders", "sales.customers"),
        ("`other-proj.sales.orders`", "`other-proj.sales.customers`"),
    ] {
        let pair = fk_pair(child, parent);
        let r = proven(&schema, &pair);
        assert_ne!(
            r.status,
            EquivalenceStatus::Proven,
            "{child} / {parent}\n{r:#?}"
        );
        assert!(
            !r.assumptions.iter().any(|a| a.contains("references")),
            "{child} / {parent}: {:?}",
            r.assumptions
        );
    }
}

#[test]
fn a_foreign_key_names_its_parent_exactly() {
    // the declared parent is another project's table: the project-less spelling is not it
    let schema = ProverSchema::new()
        .with_table(
            "sales.orders",
            TableSchema::new(["id", "customer_id"])
                .with_types([("id", "INT64"), ("customer_id", "INT64")])
                .with_not_null(["id", "customer_id"])
                .with_foreign_key(["customer_id"], "other-proj.sales.customers", ["id"]),
        )
        .with_table(
            "sales.customers",
            customers().with_not_null(["id"]).with_unique_key(["id"]),
        );
    let pair = fk_pair("sales.orders", "sales.customers");
    let r = proven(&schema, &pair);
    assert_ne!(r.status, EquivalenceStatus::Proven, "{r:#?}");
}

// ---------------------------------------------------------------- the schema itself

#[test]
fn schema_resolution_is_exact_or_a_unique_suffix_of_a_longer_key() {
    let schema = ProverSchema::new()
        .with_table("p.sales.orders", TableSchema::new(["id"]))
        .with_table("p.ops.orders", TableSchema::new(["id"]))
        .with_table("sales.customers", TableSchema::new(["id"]));
    // exact, with or without backticks
    assert_eq!(
        schema.resolve_key("p.sales.orders").as_deref(),
        Some("p.sales.orders")
    );
    assert_eq!(
        schema.resolve_key("`p.sales.orders`").as_deref(),
        Some("p.sales.orders")
    );
    assert_eq!(
        schema.resolve_key("`p`.`sales`.`orders`").as_deref(),
        Some("p.sales.orders")
    );
    // a unique suffix of a longer key
    assert_eq!(
        schema.resolve_key("sales.orders").as_deref(),
        Some("p.sales.orders")
    );
    // an ambiguous suffix
    assert_eq!(schema.resolve_key("orders"), None);
    // a longer spelling than any registered key never resolves to a shorter one
    assert_eq!(schema.resolve_key("q.sales.customers"), None);
    assert_eq!(schema.resolve_key("`q.sales.customers`"), None);
    // case is part of the name
    assert_eq!(schema.resolve_key("sales.Customers"), None);
    assert_eq!(schema.resolve_key("P.sales.orders"), None);
    assert_eq!(schema.resolve_key("p.Sales.orders"), None);
    assert_eq!(schema.resolve_key("sales.ORDERS"), None);
    // a name with nothing in common
    assert_eq!(schema.resolve_key("sales.items"), None);
    assert!(schema.table("sales.Customers").is_none());
    assert!(schema.table("sales.customers").is_some());
}

#[test]
fn registration_does_not_merge_names_that_differ_in_case_or_project() {
    let mut schema = ProverSchema::new();
    schema.add_table(
        "sales.customers",
        TableSchema::new(["id"]).with_unique_key(["id"]),
    );
    schema.add_table("Sales.customers", TableSchema::new(["id"]));
    schema.add_table("p.sales.customers", TableSchema::new(["id"]));
    assert_eq!(schema.tables.len(), 3);
    assert_eq!(schema.tables["sales.customers"].unique_keys.len(), 1);
    assert!(schema.tables["Sales.customers"].unique_keys.is_empty());
    assert!(schema.tables["p.sales.customers"].unique_keys.is_empty());
    // the same name spelled with backticks is the same table, and merges
    schema.add_table("`sales`.`customers`", TableSchema::new(["id", "name"]));
    assert_eq!(schema.tables.len(), 3);
    assert_eq!(schema.tables["sales.customers"].columns, vec!["id", "name"]);
}

#[test]
fn json_and_metadata_keep_the_case_of_table_names() {
    let schema = ProverSchema::from_json(
        r#"{"tables": {"Sales.Customers": {"columns": ["ID"], "unique_keys": [["ID"]],
            "foreign_keys": [{"columns": ["ID"], "parent": "`My-Proj.Sales.Parents`", "parent_columns": ["ID"]}]}}}"#,
    )
    .unwrap();
    assert!(schema.tables.contains_key("Sales.Customers"));
    let table = &schema.tables["Sales.Customers"];
    // column names are case-insensitive and stay lower-case
    assert_eq!(table.columns, vec!["id"]);
    assert_eq!(table.unique_keys, vec![vec!["id".to_string()]]);
    assert_eq!(table.foreign_keys[0].parent, "My-Proj.Sales.Parents");

    let meta = serde_json::json!({
        "schema": {"fields": [{"name": "Customer_ID", "type": "INTEGER"}]},
        "tableConstraints": {"foreignKeys": [{
            "referencedTable": {"projectId": "My-Proj", "datasetId": "Sales", "tableId": "Customers"},
            "columnReferences": [{"referencingColumn": "Customer_ID", "referencedColumn": "ID"}]
        }]}
    });
    let mut schema = ProverSchema::new();
    schema.add_bigquery_table("My-Proj.Sales.Orders", &meta);
    let table = &schema.tables["My-Proj.Sales.Orders"];
    assert_eq!(table.columns, vec!["customer_id"]);
    assert_eq!(table.foreign_keys[0].parent, "My-Proj.Sales.Customers");
    assert_eq!(table.foreign_keys[0].parent_columns, vec!["id"]);
}

#[test]
fn column_and_alias_spellings_stay_case_insensitive() {
    let schema = schema_for("sales.customers");
    let pair = (
        "SELECT DISTINCT ID, Name FROM sales.customers AS C".to_string(),
        "SELECT id, name FROM sales.customers AS c".to_string(),
    );
    assert_uses_declared_key(&proven(&schema, &pair), "is unique in sales.customers");
    let pair = (
        "SELECT O.id FROM sales.orders AS O LEFT JOIN sales.customers AS C ON O.cust = C.ID"
            .to_string(),
        "SELECT o.id FROM sales.orders AS o".to_string(),
    );
    assert_uses_declared_key(&proven(&schema, &pair), "is unique in sales.customers");
}

// ---------------------------------------------------------------- conditions name the table as written

#[test]
fn conditional_proofs_check_the_table_with_its_own_case() {
    // With types alone: the join is removable only if (id) is unique, and the check SQL has to
    // read the table the query reads, not a lower-cased spelling of it
    let pair = join_pair("`my-proj.Sales.Orders`", "`my-proj.Sales.Customers`");
    let schema = ProverSchema::new()
        .with_table("my-proj.Sales.Orders", orders())
        .with_table("my-proj.Sales.Customers", customers());
    let r = prove_equivalent(&pair.0, &pair.1, &options(schema));
    assert_ne!(r.status, EquivalenceStatus::Proven, "{r:#?}");
    let unique = r
        .conditions
        .iter()
        .find(|c| c.kind == ConditionKind::Unique)
        .unwrap_or_else(|| panic!("no unique-key condition: {r:#?}"));
    assert_eq!(unique.table, "my-proj.Sales.Customers");
    assert!(
        unique.check_sql.contains("`my-proj.Sales.Customers`"),
        "{}",
        unique.check_sql
    );
}

#[test]
fn names_differing_in_case_are_different_tables_without_a_schema_too() {
    for (a, b) in [
        (
            "SELECT id FROM sales.Customers",
            "SELECT id FROM sales.customers",
        ),
        (
            "SELECT id FROM Sales.customers",
            "SELECT id FROM sales.customers",
        ),
        (
            "SELECT id FROM `P.sales.customers`",
            "SELECT id FROM `p.sales.customers`",
        ),
    ] {
        let r = prove_equivalent(a, b, &ProveOptions::default());
        assert_ne!(r.status, EquivalenceStatus::Proven, "{a} / {b}\n{r:#?}");
    }
    let r = prove_equivalent(
        "SELECT id FROM `sales`.`customers`",
        "SELECT id FROM sales.customers",
        &ProveOptions::default(),
    );
    assert_eq!(r.status, EquivalenceStatus::Proven, "{r:#?}");
}

// ---------------------------------------------------------------- the other lookups

fn tie_keys() -> std::collections::HashMap<String, Vec<Vec<String>>> {
    [("sales.customers".to_string(), vec![vec!["id".to_string()]])].into()
}

fn check_ordering(schema: &ProverSchema, table: &str, deterministic: bool) {
    for sql in [
        format!("SELECT * FROM (SELECT id, payload FROM {table} ORDER BY id LIMIT 1)"),
        format!("SELECT payload, ROW_NUMBER() OVER (ORDER BY id) AS rn FROM {table}"),
    ] {
        let result = prove_equivalent(&sql, &sql, &options(schema.clone()));
        assert_eq!(result.proven(), deterministic, "{sql}: {result:#?}");
        if !deterministic {
            assert!(
                result
                    .diagnostics
                    .iter()
                    .any(|d| d.contains("same_tie_breaking")),
                "{sql}: {result:#?}"
            );
        }
    }
}

fn keyed_orders() -> ProverSchema {
    ProverSchema::new().with_table(
        "p.sales.orders",
        TableSchema::new(["id", "payload"]).with_unique_key(["ID"]),
    )
}

#[test]
fn tie_analysis_respects_an_exact_unkeyed_table() {
    let schema = keyed_orders().with_table("sales.orders", TableSchema::new(["id", "payload"]));
    check_ordering(&schema, "sales.orders", false);
    check_ordering(&schema, "p.sales.orders", true);
}

#[test]
fn tie_analysis_counts_unkeyed_suffix_candidates() {
    let schema = keyed_orders().with_table("q.sales.orders", TableSchema::new(["id", "payload"]));
    check_ordering(&schema, "sales.orders", false);
    check_ordering(&schema, "p.sales.orders", true);
}

#[test]
fn tie_analysis_accepts_only_case_matching_unambiguous_suffixes() {
    let schema = keyed_orders().with_table("q.sales.Orders", TableSchema::new(["id", "payload"]));
    check_ordering(&schema, "sales.orders", true);
    check_ordering(&schema, "sales.Orders", false);
    check_ordering(&schema, "P.sales.orders", false);
}

#[test]
fn tie_analysis_uses_a_key_only_for_the_table_it_was_declared_for() {
    let sql = |table: &str| format!("SELECT id FROM {table} ORDER BY id LIMIT 3");
    assert!(check_tie_determinism(&sql("sales.customers"), &tie_keys()).deterministic());
    assert!(check_tie_determinism(&sql("`sales`.`customers`"), &tie_keys()).deterministic());
    for other in [
        "`other-proj.sales.customers`",
        "sales.Customers",
        "Sales.customers",
    ] {
        let report = check_tie_determinism(&sql(other), &tie_keys());
        // without the key the ORDER BY leaves ties, so the LIMIT is tie-dependent
        assert!(!report.deterministic(), "{other}: {report:#?}");
    }
}

#[test]
fn evaluator_reads_the_table_named_not_a_lookalike() {
    let mut db = Database::new();
    db.insert(
        "sales.customers",
        Table {
            columns: vec!["id".into()],
            rows: vec![vec![Value::Int(1)]],
        },
    );
    let ok = |sql: &str| evaluate_sql(sql, &db);
    assert_eq!(ok("SELECT id FROM sales.customers").unwrap().rows.len(), 1);
    assert_eq!(
        ok("SELECT id FROM `sales`.`customers`").unwrap().rows.len(),
        1
    );
    // a longer spelling is another project's table, a different case another table
    for other in [
        "`other-proj.sales.customers`",
        "sales.Customers",
        "Sales.customers",
    ] {
        assert!(
            matches!(
                ok(&format!("SELECT id FROM {other}")),
                Err(EvalError::Unsupported(_))
            ),
            "{other}"
        );
    }
    // a shorter spelling names the one table it ends
    let mut db = Database::new();
    db.insert(
        "p.sales.customers",
        Table {
            columns: vec!["id".into()],
            rows: vec![vec![Value::Int(1)]],
        },
    );
    assert_eq!(
        evaluate_sql("SELECT id FROM sales.customers", &db)
            .unwrap()
            .rows
            .len(),
        1
    );
}

#[test]
fn search_respects_shortened_fk_parent() {
    let schema = ProverSchema::new()
        .with_table(
            "orders",
            TableSchema::new(["cid"])
                .with_not_null(["cid"])
                .with_foreign_key(["cid"], "sales.customers", ["id"]),
        )
        .with_table(
            "p.sales.customers",
            TableSchema::new(["id"]).with_unique_key(["id"]),
        );
    let r = prove_equivalent(
        "SELECT o.cid FROM orders o LEFT JOIN p.sales.customers c ON o.cid = c.id WHERE c.id IS NULL",
        "SELECT cid FROM orders WHERE FALSE", &options(schema));
    assert!(r.counterexample.is_none(), "{r:#?}");
}

#[test]
fn search_keeps_not_null_on_the_registered_table() {
    let schema = ProverSchema::new().with_table(
        "sales.orders",
        TableSchema::new(["id"]).with_not_null(["id"]),
    );
    let r = prove_equivalent(
        "SELECT id FROM sales.orders WHERE id IS NULL",
        "SELECT id FROM other.sales.orders WHERE FALSE",
        &options(schema),
    );
    assert!(r.counterexample.is_none(), "{r:#?}");
}

#[test]
fn search_and_evaluator_agree_on_independent_spellings() {
    let schema = ProverSchema::new()
        .with_table(
            "p.sales.orders",
            TableSchema::new(["id"]).with_not_null(["id"]),
        )
        .with_table("q.sales.orders", TableSchema::new(["id"]));
    for (a, b, facts) in [
        ("sales.orders", "other.sales.orders", None),
        ("p.sales.orders", "p.sales.Orders", Some(&schema)),
        ("sales.orders", "p.sales.orders", Some(&schema)),
        ("p.sales.orders", "q.sales.orders", Some(&schema)),
    ] {
        let left = format!("SELECT id FROM {a}");
        let right = format!("SELECT id FROM {b}");
        let found = search::find_counterexample(
            &kumosql_sql::parse_query(&left).unwrap(),
            &kumosql_sql::parse_query(&right).unwrap(),
            facts,
            &SearchConfig::default(),
            Comparison::Equal,
        )
        .unwrap_or_else(|| panic!("expected independent data for {a} and {b}"));
        assert_eq!(found.database.tables.len(), 2);
        for (name, sql, result) in [(a, left, found.left), (b, right, found.right)] {
            assert_eq!(found.database.tables[name].rows, result.rows);
            assert_eq!(evaluate_sql(&sql, &found.database).unwrap(), result);
        }
    }
}

#[test]
fn search_resolves_both_fk_endpoints_before_generation() {
    for (declared, queried) in [
        ("sales.customers", "p.sales.customers"),
        ("p.sales.customers", "sales.customers"),
        ("p.sales.customers", "p.sales.customers"),
    ] {
        let schema = ProverSchema::new()
            .with_table(
                "p.sales.orders",
                TableSchema::new(["cid"])
                    .with_not_null(["cid"])
                    .with_foreign_key(["cid"], declared, ["id"]),
            )
            .with_table(
                "p.sales.customers",
                TableSchema::new(["id"]).with_unique_key(["id"]),
            );
        let left = kumosql_sql::parse_query(&format!(
            "SELECT o.cid FROM sales.orders o JOIN {queried} c ON o.cid = c.id"
        ))
        .unwrap();
        let right = kumosql_sql::parse_query("SELECT cid FROM p.sales.orders WHERE FALSE").unwrap();
        let (specs, inferred) = search::infer_specs(&[&left, &right], Some(&schema)).unwrap();
        assert!(!inferred);
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].foreign_keys[0].parent, "p.sales.customers");
        let mut db = search::search(
            &left,
            &right,
            &specs,
            inferred,
            &SearchConfig::default(),
            Comparison::Equal,
        )
        .unwrap()
        .database;
        assert!(search::satisfies(&db, &specs));
        db.tables["p.sales.customers"].rows.clear();
        assert!(!search::satisfies(&db, &specs));
    }
}

#[test]
fn search_declines_uncheckable_foreign_keys() {
    for parent in [
        "sales.customers",
        "p.sales.Customers",
        "missing",
        "q.sales.customers",
    ] {
        let schema = ProverSchema::new()
            .with_table(
                "orders",
                TableSchema::new(["cid"])
                    .with_not_null(["cid"])
                    .with_foreign_key(["cid"], parent, ["id"]),
            )
            .with_table("p.sales.customers", TableSchema::new(["id"]))
            .with_table("q.sales.customers", TableSchema::new(["id"]));
        let r = prove_equivalent(
            "SELECT cid FROM orders",
            "SELECT id FROM p.sales.customers WHERE FALSE",
            &options(schema),
        );
        assert!(r.counterexample.is_none(), "{r:#?}");
    }
}
