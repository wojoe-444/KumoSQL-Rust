//! Exact output, quoting, naming, stability and refusals.

use kumosql_checks::{
    dataform_assertion, violation_sql, CheckError, CheckOptions, TableRef, Unsupported,
};
use kumosql_facts::{col, lit, Fact, FactError, Matching, Predicate};
use kumosql_prover::eval::{evaluate_sql, Database, Table};
use kumosql_prover::Value as Sv;

fn sql(fact: &Fact) -> String {
    violation_sql(fact, &CheckOptions::new()).unwrap().sql
}

#[test]
fn unique_sql_matching_exact_text() {
    let fact = Fact::unique("orders")
        .columns(["b", "a"])
        .filter(Predicate::eq(col("region"), lit("EU")))
        .matching(Matching::Sql)
        .build()
        .unwrap();
    assert_eq!(
        sql(&fact),
        "SELECT\n  _t.`a` AS `a`,\n  _t.`b` AS `b`,\n  COUNT(*) AS `violating_rows`\n\
         FROM `orders` AS _t\nWHERE (_t.`region` = 'EU')\n  AND _t.`a` IS NOT NULL\n  \
         AND _t.`b` IS NOT NULL\nGROUP BY _t.`a`, _t.`b`\nHAVING COUNT(*) > 1"
    );
}

#[test]
fn null_safe_inclusion_exact_text() {
    let fact = Fact::inclusion("orders", ["cust"])
        .references("customers", ["id"])
        .matching(Matching::NullSafe)
        .build()
        .unwrap();
    assert_eq!(
        sql(&fact),
        "SELECT\n  _c.`cust` AS `cust`,\n  COUNT(*) AS `violating_rows`\nFROM `orders` AS _c\n\
         WHERE NOT EXISTS (\n    SELECT 1\n    FROM `customers` AS _p\n    \
         WHERE _p.`id` IS NOT DISTINCT FROM _c.`cust`\n  )\nGROUP BY _c.`cust`"
    );
}

#[test]
fn functional_dependency_uses_the_null_safe_group_check() {
    let fact = Fact::functional_dependency("t", ["a"], ["b"])
        .build()
        .unwrap();
    assert_eq!(
        sql(&fact),
        "SELECT\n  _t.`a` AS `a`,\n  COUNT(*) AS `violating_rows`\nFROM `t` AS _t\nGROUP BY _t.`a`\n\
         HAVING COUNT(DISTINCT _t.`b`) > 1 OR (COUNT(_t.`b`) > 0 AND COUNT(_t.`b`) < COUNT(*))"
    );
}

#[test]
fn output_is_stable_for_equal_fact_ids() {
    // two spellings of one fact: column order, `>` versus `<`
    let a = Fact::unique("t")
        .columns(["x", "y"])
        .filter(Predicate::gt(col("z"), lit(1)))
        .build()
        .unwrap();
    let b = Fact::unique("t")
        .columns(["y", "x"])
        .filter(Predicate::lt(lit(1), col("z")))
        .build()
        .unwrap();
    assert_eq!(a.id(), b.id());
    assert_eq!(sql(&a), sql(&b));
    let (da, db) = (
        dataform_assertion(&a, &CheckOptions::new()).unwrap(),
        dataform_assertion(&b, &CheckOptions::new()).unwrap(),
    );
    assert_eq!(da, db);
    // and the output does not change from run to run
    assert_eq!(sql(&a), sql(&a));
}

#[test]
fn identifiers_are_quoted_and_cannot_break_out() {
    let fact = Fact::unique("p.d.we`ird\\name")
        .columns(["a`; DROP TABLE x; --", "b c"])
        .build()
        .unwrap();
    let text = sql(&fact);
    assert!(text.contains("FROM `p.d.we\\`ird\\\\name` AS _t"), "{text}");
    assert!(text.contains("_t.`a\\`; DROP TABLE x; --`"), "{text}");
    assert!(text.contains("_t.`b c`"));
}

#[test]
fn string_literals_are_escaped_and_cannot_break_out() {
    let nasty = "x' OR 1=1; --\\\n\t\u{1}";
    let fact = Fact::row_predicate("t", Predicate::ne(col("s"), lit(nasty)))
        .build()
        .unwrap();
    let text = sql(&fact);
    assert!(
        text.contains(r"'x\' OR 1=1; --\\\n\t\u0001'"),
        "unexpected literal escaping in {text}"
    );
    // it executes, and the literal means the original string
    let mut db = Database::new();
    db.insert(
        "t",
        Table {
            columns: vec!["s".into()],
            rows: vec![
                vec![Sv::Str(nasty.to_owned())],
                vec![Sv::Str("other".into())],
            ],
        },
    );
    // `s <> nasty` is TRUE only for "other", so the row equal to the literal violates
    let rows = evaluate_sql(&text, &db).unwrap().rows;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0], Sv::Str(nasty.to_owned()));
}

#[test]
fn integer_literals_are_unambiguous() {
    let fact = Fact::row_predicate(
        "t",
        Predicate::in_list(col("a"), [i64::MIN, -1, 0, i64::MAX]),
    )
    .build()
    .unwrap();
    let text = sql(&fact);
    assert!(text.contains("(-1)"), "{text}");
    assert!(
        text.contains("CAST('-9223372036854775808' AS INT64)"),
        "{text}"
    );
    assert!(text.contains("9223372036854775807"));
}

#[test]
fn output_columns_never_collide_with_key_columns() {
    // a key named like the count column, and a column named like an alias
    let fact = Fact::unique("t")
        .columns(["violating_rows", "_t"])
        .build()
        .unwrap();
    let check = violation_sql(&fact, &CheckOptions::new()).unwrap();
    assert_eq!(check.columns, ["_t", "violating_rows", "violating_rows_"]);
    assert!(check.sql.contains("FROM `t` AS _t_"), "{}", check.sql);
    let mut db = Database::new();
    db.insert(
        "t",
        Table {
            columns: vec!["violating_rows".into(), "_t".into()],
            rows: vec![vec![Sv::Int(1), Sv::Int(2)], vec![Sv::Int(1), Sv::Int(2)]],
        },
    );
    let rows = evaluate_sql(&check.sql, &db).unwrap().rows;
    assert_eq!(rows, vec![vec![Sv::Int(2), Sv::Int(1), Sv::Int(2)]]);
}

#[test]
fn empty_tables_and_empty_scopes_never_violate() {
    let facts = [
        Fact::unique("t").columns(["a"]).build().unwrap(),
        Fact::not_null("t", "a").build().unwrap(),
        Fact::functional_dependency("t", ["a"], ["b"])
            .build()
            .unwrap(),
        Fact::functional_dependency("t", Vec::<&str>::new(), ["b"])
            .build()
            .unwrap(),
        Fact::row_predicate("t", Predicate::False).build().unwrap(),
        Fact::inclusion("t", ["a"])
            .references("t", ["b"])
            .bag()
            .build()
            .unwrap(),
    ];
    let mut db = Database::new();
    db.insert(
        "t",
        Table {
            columns: vec!["a".into(), "b".into()],
            rows: vec![],
        },
    );
    for fact in facts {
        assert!(
            evaluate_sql(&sql(&fact), &db).unwrap().rows.is_empty(),
            "{fact}"
        );
    }
}

#[test]
fn references_and_identity_options() {
    let fact = Fact::inclusion("orders", ["c"])
        .references("customers", ["id"])
        .build()
        .unwrap();
    let options = CheckOptions::new()
        .bind("orders", TableRef::table("proj.ds.orders"))
        .bind("customers", TableRef::dataform_in("staging", "customers"));
    // plain SQL cannot resolve a Dataform reference
    assert_eq!(
        violation_sql(&fact, &options).unwrap_err(),
        CheckError::Unsupported(Unsupported::DataformReferenceInSql {
            relation: "customers".into()
        })
    );
    let assertion = dataform_assertion(&fact, &options).unwrap();
    assert!(assertion.source.contains("FROM `proj.ds.orders` AS _c"));
    assert!(assertion
        .source
        .contains("${ref(\"staging\", \"customers\")}"));
    assert_eq!(assertion.dependencies, ["staging.customers"]);

    let not_null = Fact::not_null("orders", "c").build().unwrap();
    let with_identity = CheckOptions::new().identity("orders", ["order_id"]);
    let check = violation_sql(&not_null, &with_identity).unwrap();
    assert_eq!(check.columns, ["order_id"]);
    assert_eq!(
        check.sql,
        "SELECT\n  _t.`order_id` AS `order_id`\nFROM `orders` AS _t\nWHERE _t.`c` IS NULL"
    );
}

#[test]
fn dataform_assertion_shape() {
    let fact = Fact::unique("stg_orders")
        .columns(["order_id"])
        .build()
        .unwrap();
    let assertion =
        dataform_assertion(&fact, &CheckOptions::new().assertion_name("orders_pk")).unwrap();
    assert_eq!(assertion.name, "orders_pk");
    assert_eq!(assertion.file_name, "orders_pk.sqlx");
    assert_eq!(assertion.dependencies, ["stg_orders"]);
    assert!(assertion
        .source
        .starts_with("config {\n  type: \"assertion\",\n  name: \"orders_pk\","));
    assert!(assertion
        .source
        .contains("FROM ${ref(\"stg_orders\")} AS _t"));
    assert!(assertion.source.ends_with("HAVING COUNT(*) > 1\n"));

    // default name is stable and derived from the fact
    let default = dataform_assertion(&fact, &CheckOptions::new()).unwrap();
    assert!(
        default.name.starts_with("kumosql_unique_"),
        "{}",
        default.name
    );
    assert_eq!(default.name.len(), "kumosql_unique_".len() + 16);

    for bad in ["", "1abc", "a-b", "a b", "a\"}"] {
        assert_eq!(
            dataform_assertion(&fact, &CheckOptions::new().assertion_name(bad)).unwrap_err(),
            CheckError::Unsupported(Unsupported::AssertionName { name: bad.into() })
        );
    }
}

#[test]
fn dataform_description_cannot_break_the_config_block() {
    let fact = Fact::row_predicate("t", Predicate::ne(col("s"), lit("\"}\n${evil}")))
        .build()
        .unwrap();
    // text with `${` is refused for the SQLX body ...
    assert!(matches!(
        dataform_assertion(&fact, &CheckOptions::new()),
        Err(CheckError::Unsupported(Unsupported::SqlxText {
            what: "string literal"
        }))
    ));
    // ... but the plain SQL is fine, and its standalone comment cannot be escaped
    let check = violation_sql(&fact, &CheckOptions::new()).unwrap();
    let script = check.standalone();
    let header: Vec<&str> = script.lines().take_while(|l| l.starts_with("--")).collect();
    assert_eq!(header.len(), 5, "{script}");
    assert!(script.ends_with(";\n"));
}

#[test]
fn sqlx_refuses_text_it_could_reinterpret() {
    let cases = [
        (
            Fact::unique("t").columns(["a${b}"]).build().unwrap(),
            "identifier",
        ),
        (
            Fact::unique("t").columns(["a`b"]).build().unwrap(),
            "identifier",
        ),
        (
            Fact::row_predicate("t", Predicate::eq(col("a"), lit("it's")))
                .build()
                .unwrap(),
            "string literal",
        ),
    ];
    for (fact, what) in cases {
        assert_eq!(
            dataform_assertion(&fact, &CheckOptions::new()).unwrap_err(),
            CheckError::Unsupported(Unsupported::SqlxText { what }),
            "{fact}"
        );
        // the plain SQL output stays available
        violation_sql(&fact, &CheckOptions::new()).unwrap();
    }
    // a relation that is not a ref name must be bound explicitly
    let fact = Fact::unique("proj.ds.t").columns(["a"]).build().unwrap();
    assert!(matches!(
        dataform_assertion(&fact, &CheckOptions::new()),
        Err(CheckError::Unsupported(Unsupported::DataformName { .. }))
    ));
    let bound = CheckOptions::new().bind("proj.ds.t", TableRef::table("proj.ds.t"));
    assert!(dataform_assertion(&fact, &bound).is_ok());
}

#[test]
fn unsupported_and_invalid_facts_return_reasons() {
    let custom = Fact::custom("acme/monotone").build().unwrap();
    let err = violation_sql(&custom, &CheckOptions::new()).unwrap_err();
    assert_eq!(
        err.unsupported(),
        Some(&Unsupported::CustomFact {
            kind: "acme/monotone".into()
        })
    );
    assert!(err.to_string().contains("acme/monotone"));
    assert!(dataform_assertion(&custom, &CheckOptions::new()).is_err());

    // an ill-formed fact is rejected, not rendered
    let trivial: Fact = serde_json::from_value(serde_json::json!({
        "fact": "functional_dependency",
        "scope": {"relation": "t"},
        "determinant": ["a"],
        "dependent": ["a"],
        "determinant_matching": "null_safe"
    }))
    .unwrap();
    assert_eq!(
        violation_sql(&trivial, &CheckOptions::new()).unwrap_err(),
        CheckError::InvalidFact(FactError::TrivialDependency)
    );
    let empty_in: Fact = serde_json::from_value(serde_json::json!({
        "fact": "row_predicate",
        "scope": {"relation": "t"},
        "predicate": {"op": "in", "term": {"term": "column", "name": "a"}, "values": []},
        "unknown": "violates"
    }))
    .unwrap();
    assert_eq!(
        violation_sql(&empty_in, &CheckOptions::new()).unwrap_err(),
        CheckError::InvalidFact(FactError::EmptyInList)
    );
}

#[test]
fn diagnostics_name_structure_not_values() {
    let fact = Fact::custom("acme/secret_kind").build().unwrap();
    let text = violation_sql(&fact, &CheckOptions::new())
        .unwrap_err()
        .to_string();
    assert!(!text.contains("password"));
    let literal = Fact::row_predicate("t", Predicate::eq(col("s"), lit("hunter2${")))
        .build()
        .unwrap();
    let message = dataform_assertion(&literal, &CheckOptions::new())
        .unwrap_err()
        .to_string();
    assert!(!message.contains("hunter2"), "{message}");
}
