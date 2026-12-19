use kumosql_types::{infer_query, GType, TypedColumn};

use super::common;
use common::{catalog, clean, columns, infer};

#[test]
fn where_select_order_limit_distinct() {
    assert_eq!(
        clean("FROM orders |> WHERE amount > 0 |> SELECT id, cid"),
        ["id:INT64", "cid:STRING"]
    );
    assert_eq!(
        clean("FROM orders |> SELECT cid |> DISTINCT |> ORDER BY cid |> LIMIT 10"),
        ["cid:STRING"]
    );
    assert_eq!(
        clean("SELECT id, price FROM orders |> WHERE price > 1 |> SELECT price * 2 AS p2"),
        ["p2:FLOAT64"]
    );
    // a FROM with no operators is a query of its own
    assert_eq!(clean("FROM customers").len(), 5);
}

#[test]
fn extend_set_drop_rename() {
    assert_eq!(
        clean("FROM orders |> EXTEND amount * 2 AS a2 |> DROP items, tags, meta, loc |> SET price = price * 2 |> RENAME cid AS customer"),
        ["id:INT64", "customer:STRING", "amount:NUMERIC", "price:FLOAT64", "ts:TIMESTAMP", "d:DATE", "a2:NUMERIC"]
    );
    // a column that is not there makes the relation unknown, never a guess
    assert!(infer("FROM orders |> DROP nope").columns.is_none());
    assert!(infer("FROM orders |> RENAME nope AS x").columns.is_none());
    assert!(infer("FROM orders |> SET nope = 1").columns.is_none());
}

#[test]
fn aggregate() {
    assert_eq!(
        clean("FROM orders |> AGGREGATE SUM(amount) AS total, COUNT(*) AS n GROUP BY cid"),
        ["cid:STRING", "total:NUMERIC", "n:INT64"]
    );
    assert_eq!(
        clean("FROM orders |> AGGREGATE MAX(ts) AS last GROUP AND ORDER BY cid, d"),
        ["cid:STRING", "d:DATE", "last:TIMESTAMP"]
    );
    assert_eq!(
        clean("FROM orders |> AGGREGATE AVG(price) AS a"),
        ["a:FLOAT64"]
    );
    assert!(infer("FROM orders |> AGGREGATE COUNT(*) AS n GROUP BY 1")
        .columns
        .is_none());
    assert_eq!(
        clean("FROM orders |> WHERE price > 1 |> AGGREGATE SUM(amount) AS total, COUNT(*) AS n GROUP BY cid |> EXTEND total / n AS avg_amt |> RENAME cid AS customer"),
        ["customer:STRING", "total:NUMERIC", "n:INT64", "avg_amt:NUMERIC"]
    );
}

#[test]
fn as_and_join() {
    assert_eq!(clean("FROM orders |> AS o |> SELECT o.id"), ["id:INT64"]);
    assert_eq!(
        clean(
            "FROM orders AS o |> JOIN customers AS c ON o.cid = c.id |> SELECT o.id, c.name, c.vip"
        ),
        ["id:INT64", "name:STRING", "vip:BOOL"]
    );
    assert_eq!(
        clean("FROM orders |> SELECT cid AS k, id |> JOIN (SELECT id AS k, name FROM customers) USING (k)"),
        ["k:STRING", "id:INT64", "name:STRING"]
    );
}

#[test]
fn set_operations() {
    assert_eq!(
        clean("FROM orders |> SELECT id |> UNION ALL (SELECT 2.5)"),
        ["id:FLOAT64"]
    );
    assert_eq!(
        clean("FROM orders |> SELECT id, cid |> UNION ALL BY NAME (SELECT 'x' AS cid, 1 AS id)"),
        ["id:INT64", "cid:STRING"]
    );
    assert!(infer("FROM orders |> SELECT id |> UNION ALL (SELECT 1, 2)")
        .columns
        .is_none());
}

#[test]
fn call_uses_declared_table_functions() {
    let mut c = catalog();
    c.add_table_function(
        "my_tvf",
        Some(vec![
            TypedColumn::new("x", Some(GType::Int64)),
            TypedColumn::new("y", Some(GType::String)),
        ]),
    );
    let r = infer_query("FROM orders |> CALL my_tvf(1)", &c);
    assert_eq!(columns(&r), ["x:INT64", "y:STRING"]);
    let r = infer_query("FROM orders |> CALL unknown_tvf(1)", &c);
    assert!(r.columns.is_none());
}

#[test]
fn findings_are_not_reported_inside_pipes() {
    let r = infer("FROM orders |> SELECT nope");
    assert!(r.findings.is_empty());
    assert_eq!(columns(&r), ["nope:?"]);
    // but they are outside it
    let r = infer("SELECT nope FROM (FROM orders |> SELECT id)");
    assert_eq!(r.findings.len(), 1);
}

#[test]
fn nested_and_cte_pipes() {
    assert_eq!(
        clean("SELECT * FROM (FROM orders |> SELECT id)"),
        ["id:INT64"]
    );
    assert_eq!(
        clean(
            "WITH p AS (FROM orders |> AGGREGATE COUNT(*) AS n GROUP BY cid) SELECT cid, n FROM p"
        ),
        ["cid:STRING", "n:INT64"]
    );
    assert_eq!(
        clean("FROM orders |> WHERE id IN (FROM orders |> SELECT id) |> SELECT cid"),
        ["cid:STRING"]
    );
}

#[test]
fn unknown_input_stays_unknown() {
    let r = infer("FROM mystery |> SELECT a, b |> EXTEND a + 1 AS c");
    assert_eq!(columns(&r), ["a:?", "b:?", "c:?"]);
    assert!(infer("FROM mystery |> EXTEND 1 AS c").columns.is_none());
    // a range variable with the name of a column leaves the relation unknown
    assert!(infer("FROM orders AS id |> SELECT id").columns.is_none());
}

#[test]
fn unnest_in_pipe_from() {
    assert_eq!(
        clean("FROM orders, UNNEST(items) AS it |> SELECT it.sku, id"),
        ["sku:STRING", "id:INT64"]
    );
}
