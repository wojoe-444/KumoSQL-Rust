use kumosql_eval::{
    database::TableFunction, evaluate, Database, EvalFailure, EvalOptions, EvalType, Table, Value,
};

fn table(id: i64) -> Table {
    Table::with_types(&[("id", "INT64")], vec![vec![Value::Int64(id)]]).unwrap()
}

const MODEL: &str = r#"
-- ${ref("comment")}
config {
  type: "incremental", database: "p", schema: "mart", name: "latest",
  description: docs.description
}
js { throw new Error("not executed"); }
pre_operations { DELETE FROM ${self()} WHERE TRUE; }
WITH source AS (SELECT orders.id FROM ${ref("raw", "orders")})
SELECT id + @offset AS next_id FROM source
WHERE id > (SELECT MAX(id) FROM ${self()})
/* ${when(incremental(), "AND FALSE")} */
post_operations { SELECT ${unknown()}; }
"#;

#[test]
fn full_sqlx_reads_caller_tables_and_preserves_options() {
    let db = Database::with_tables([
        ("p.raw.orders", table(7)),
        ("p.mart.latest", table(4)),
        ("other.latest", table(8)),
    ]);
    let options = EvalOptions::default().with_param("offset", EvalType::Int64, Value::Int64(2));
    let actual = evaluate(MODEL, &db, &options).unwrap();
    assert_eq!(actual.rows, vec![vec![Value::Int64(9)]]);
    let plain = "SELECT id + @offset AS next_id FROM p.raw.orders
                 WHERE id > (SELECT MAX(id) FROM p.mart.latest)";
    assert_eq!(actual, evaluate(plain, &db, &options).unwrap());
    let conditional = MODEL.replace("/* ", "").replace(" */", "");
    assert!(evaluate(&conditional, &db, &options)
        .unwrap_err()
        .is_unsupported());
}

#[test]
fn literal_calls_are_bound_only_in_table_positions() {
    let db = Database::with_tables([("my-project.raw.orders", table(7))]);
    for call in [
        r#"${ref("orders")}"#,
        "${resolve('raw', 'orders')}",
        "${ref('my-project', 'raw', 'orders')}",
        "${resolve({database: 'my-project', schema: 'raw', name: 'orders'})}",
    ] {
        let sql = format!("SELECT a.id FROM {call} a JOIN {call} b USING(id)");
        assert_eq!(
            evaluate(&sql, &db, &EvalOptions::default()).unwrap().rows,
            vec![vec![Value::Int64(7)]]
        );
    }
    // The dataset qualifier also names a range variable with an array column.
    let sql = "SELECT o.id FROM (SELECT [99] AS orders) raw
               CROSS JOIN ${ref('raw', 'orders')} o";
    assert_eq!(
        evaluate(sql, &db, &EvalOptions::default()).unwrap().rows,
        vec![vec![Value::Int64(7)]]
    );
}

#[test]
fn no_placeholders_or_guessed_targets() {
    let db = Database::with_tables([
        ("orders", table(7)),
        ("__sqlx_token_000__", table(8)),
        ("self", table(9)),
    ]);
    for sql in [
        "SELECT * FROM ${self()}",
        "config { name: 'orders', schema: vars.schema }\nSELECT * FROM ${self()}",
        "SELECT * FROM ${ref(vars.table)}",
        "SELECT * FROM ${ref('.orders')}",
        "SELECT * FROM ${ref('orders') + private_value}",
        "SELECT * FROM ${resolve({schema: private_value, name: 'orders'})}",
        "SELECT * FROM ${when(incremental(), ref('orders'), self())}",
        "SELECT * FROM ${ref('orders')} WHERE TRUE ${when(incremental(), 'AND FALSE')}",
        "SELECT * FROM ${ref(`order${suffix}`)}",
        "SELECT '${private_value}'",
        "SELECT '${ref(\"orders\")}'",
        "SELECT 1 AS ${ref('orders')}",
        "SELECT * FROM raw.${ref('orders')}",
        "SELECT * FROM `${ref('orders')}`",
        "SELECT 1 # ${private_value}",
        "WITH orders AS (SELECT 99 AS id) SELECT * FROM ${ref('orders')}",
        "config { name: 'private_value' }",
        "config {\nSELECT 1",
        "SELECT ${private_value",
        "config {}\nSELECT 1; SELECT 2",
        "config {}\nDELETE FROM ${ref('orders')} WHERE TRUE",
    ] {
        let error = evaluate(sql, &db, &EvalOptions::default()).unwrap_err();
        assert!(error.is_unsupported(), "{sql} returned {error}");
        assert!(!error.message().contains("private_value"));
    }
}

#[test]
fn normal_lookup_and_query_errors_are_preserved() {
    let db = Database::with_tables([("a.orders", table(7)), ("b.orders", table(8))]);
    let run = |sql| evaluate(sql, &db, &EvalOptions::default());
    assert!(run("SELECT * FROM ${ref('orders')}")
        .unwrap_err()
        .is_unsupported());
    assert!(run("SELECT * FROM ${ref('missing')}")
        .unwrap_err()
        .is_analysis_error());
    assert!(matches!(
        run("config {}\nSELECT 1 / 0"),
        Err(EvalFailure::RuntimeError(_))
    ));
    assert_eq!(
        run("SELECT 1 -- ${private_value}").unwrap(),
        run("SELECT 1").unwrap()
    );
    assert_eq!(
        run("SELECT '''a\nconfig {}\nb'''").unwrap().rows,
        vec![vec![Value::String("a\nconfig {}\nb".into())]]
    );
}

#[test]
fn table_function_definitions_use_the_same_rules() {
    let definition = "config {type: 'operations'}\njs { throw 1; }\nCREATE TABLE FUNCTION ids() AS SELECT id FROM ${ref('orders')}";
    let (name, _) = TableFunction::from_sql(definition).unwrap();
    assert_eq!(name, "ids");
    let mut db = Database::new();
    db.add_table_function_sql(definition).unwrap();
    db.add("orders", table(7));
    assert_eq!(
        evaluate("SELECT * FROM ids()", &db, &EvalOptions::default())
            .unwrap()
            .rows,
        vec![vec![Value::Int64(7)]]
    );
    let opaque = definition.replace("ref('orders')", "ref(variable)");
    assert!(db
        .add_table_function_sql(&opaque)
        .unwrap_err()
        .is_unsupported());
}

#[test]
fn explicit_paths_require_the_entire_literal_call() {
    let db = Database::with_tables([("orders", table(7)), ("p.orders", table(8))]);
    for call in [
        "${ref({name:'orders',extra:'ignored'})}",
        "${resolve({name: variable, name:'orders'})}",
        "${ref({database:'p',name:'orders'})}",
    ] {
        let sql = format!("SELECT id FROM {call}");
        assert!(
            evaluate(&sql, &db, &EvalOptions::default())
                .unwrap_err()
                .is_unsupported(),
            "{call}"
        );
    }
}
