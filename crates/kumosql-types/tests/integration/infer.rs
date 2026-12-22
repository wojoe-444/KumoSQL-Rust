use kumosql_bq::dryrun::Field;
use kumosql_sql::ast::{Expr, SetExpr, Statement};
use kumosql_types::{
    infer_ast, infer_query, infer_statement, FindingCode, GType, TypeCatalog, TypedColumn,
};

use super::common;
use common::{catalog, clean, columns, infer, ty};

fn codes(sql: &str) -> Vec<FindingCode> {
    infer(sql).findings.iter().map(|f| f.code).collect()
}

#[test]
fn selects_expressions_and_implicit_names() {
    assert_eq!(
        clean("SELECT id, cid AS customer, amount * 2 AS doubled, price + 1 AS p1, id / 2 AS half, -id AS neg FROM orders"),
        ["id:INT64", "customer:STRING", "doubled:NUMERIC", "p1:FLOAT64", "half:FLOAT64", "neg:INT64"]
    );
    assert_eq!(
        clean("SELECT o.id, orders.cid FROM proj.sales.orders AS o, sales.orders"),
        ["id:INT64", "cid:STRING"]
    );
    assert_eq!(clean("SELECT (price) FROM orders"), ["price:FLOAT64"]);
}

#[test]
fn literals_and_typed_literals() {
    assert_eq!(
        clean("SELECT 1 AS i, 1.5 AS f, 'x' AS s, b'x' AS b, TRUE AS t, NULL AS n, DATE '2024-01-01' AS d, TIMESTAMP '2024-01-01' AS ts, NUMERIC '1.5' AS num, JSON '{}' AS j, INTERVAL 1 DAY AS iv, 0x1F AS hex"),
        ["i:INT64", "f:FLOAT64", "s:STRING", "b:BYTES", "t:BOOL", "n:INT64", "d:DATE", "ts:TIMESTAMP", "num:NUMERIC", "j:JSON", "iv:INTERVAL", "hex:INT64"]
    );
    let r = infer("SELECT 1 AS a, COUNT(*) AS n, NULL AS z FROM orders");
    let required: Vec<Option<bool>> = r.columns.unwrap().iter().map(|c| c.required).collect();
    assert_eq!(required, [Some(true), Some(true), None]);
}

#[test]
fn aggregates_and_windows() {
    assert_eq!(
        clean("SELECT cid, COUNT(*) AS n, SUM(amount) AS total, AVG(price) AS avg_price, MAX(ts) AS last_ts, ARRAY_AGG(id ORDER BY ts LIMIT 3) AS ids, STRING_AGG(cid, ',') AS cids, COUNTIF(price > 10) AS big FROM orders GROUP BY cid"),
        ["cid:STRING", "n:INT64", "total:NUMERIC", "avg_price:FLOAT64", "last_ts:TIMESTAMP", "ids:ARRAY<INT64>", "cids:STRING", "big:INT64"]
    );
    assert_eq!(
        clean("SELECT id, ROW_NUMBER() OVER (PARTITION BY cid ORDER BY ts) AS rn, LAG(price) OVER (ORDER BY ts) AS prev, SUM(amount) OVER (PARTITION BY cid) AS running FROM orders QUALIFY rn = 1"),
        ["id:INT64", "rn:INT64", "prev:FLOAT64", "running:NUMERIC"]
    );
}

#[test]
fn ctes_joins_and_subqueries() {
    assert_eq!(
        clean("WITH c AS (SELECT id AS cust_id, name FROM customers), o AS (SELECT cid, SUM(amount) AS total FROM orders GROUP BY cid) SELECT c.name, o.total FROM o JOIN c ON o.cid = c.cust_id"),
        ["name:STRING", "total:NUMERIC"]
    );
    assert_eq!(
        clean("SELECT t.x, t.y FROM (SELECT id AS x, price * 2 AS y FROM orders) AS t"),
        ["x:INT64", "y:FLOAT64"]
    );
    assert_eq!(
        clean("SELECT (SELECT MAX(price) FROM orders) AS top, EXISTS(SELECT 1 FROM orders) AS any_rows, id IN (SELECT id FROM orders) AS present, ARRAY(SELECT cid FROM orders) AS cids FROM orders"),
        ["top:FLOAT64", "any_rows:BOOL", "present:BOOL", "cids:ARRAY<STRING>"]
    );
    // a correlated subquery sees the outer FROM
    assert_eq!(
        clean(
            "SELECT (SELECT MAX(c.name) FROM customers c WHERE c.id = o.cid) AS who FROM orders o"
        ),
        ["who:STRING"]
    );
    // a CTE shadows a catalog table of the same name
    assert_eq!(
        clean("WITH orders AS (SELECT 'x' AS id) SELECT id FROM orders"),
        ["id:STRING"]
    );
}

#[test]
fn join_using_merges_star_columns() {
    assert_eq!(
        clean("SELECT * FROM (SELECT cid, id FROM orders) a JOIN (SELECT id AS cid, name FROM customers) b USING (cid)"),
        ["cid:STRING", "id:INT64", "name:STRING"]
    );
    // USING columns of different types: the merged column is not known
    assert_eq!(
        clean("SELECT k FROM (SELECT id AS k FROM orders) a JOIN (SELECT id AS k FROM customers) b USING (k)"),
        ["k:?"]
    );
}

#[test]
fn outer_joins_forget_required_columns() {
    let mut c = TypeCatalog::new();
    c.add_table_with_nullability("a", vec![("k".into(), Some(GType::Int64), Some(false))]);
    c.add_table_with_nullability("b", vec![("v".into(), Some(GType::Int64), Some(false))]);
    let inner = infer_query("SELECT * FROM a CROSS JOIN b", &c);
    assert!(inner
        .columns
        .unwrap()
        .iter()
        .all(|col| col.required == Some(true)));
    let outer = infer_query("SELECT * FROM a LEFT JOIN b ON TRUE", &c);
    assert!(outer
        .columns
        .unwrap()
        .iter()
        .all(|col| col.required.is_none()));
}

#[test]
fn a_named_column_stays_required() {
    let mut c = TypeCatalog::new();
    c.add_table_with_nullability(
        "a",
        vec![
            ("k".into(), Some(GType::Int64), Some(false)),
            ("n".into(), Some(GType::Int64), None),
        ],
    );
    c.add_table_with_nullability("b", vec![("v".into(), Some(GType::Int64), Some(false))]);
    let required = |sql: &str| -> Vec<bool> {
        let result = infer_query(sql, &c);
        let columns = result.columns.expect(sql);
        columns.iter().map(|c| c.required == Some(true)).collect()
    };
    for (sql, expected) in [
        (
            "SELECT k, a.k AS r, (k) AS p, n FROM a",
            vec![true, true, true, false],
        ),
        ("SELECT x.k FROM (SELECT k FROM a) AS x", vec![true]),
        (
            "WITH x AS (SELECT k AS r FROM a) SELECT r FROM x",
            vec![true],
        ),
        (
            "FROM a |> SELECT k, n |> RENAME k AS r |> SELECT r, n",
            vec![true, false],
        ),
        (
            "FROM a |> AGGREGATE COUNT(*) AS c GROUP BY k, n",
            vec![true, false, true],
        ),
        // an expression over a column that is never NULL may still be NULL
        (
            "SELECT NULLIF(k, 1) AS r, MAX(k) AS m FROM a",
            vec![false, false],
        ),
        // the rows an outer join adds, and the subtotal rows of grouping sets
        (
            "SELECT a.k, v FROM a LEFT JOIN b ON TRUE",
            vec![false, false],
        ),
        (
            "FROM a |> LEFT JOIN b ON TRUE |> SELECT k, v",
            vec![false, false],
        ),
        (
            "SELECT k, COUNT(*) AS c FROM a GROUP BY ROLLUP(k)",
            vec![false, true],
        ),
        ("SELECT k FROM a GROUP BY k", vec![true]),
        // an alias of an UNNEST hides the column of the same name
        ("SELECT k FROM b, UNNEST([1, NULL]) AS k", vec![false]),
    ] {
        assert_eq!(required(sql), expected, "{sql}");
    }
}

#[test]
fn unnest_and_array_paths() {
    assert_eq!(
        clean("SELECT o.id, item.sku, item.qty, pos FROM orders o, UNNEST(o.items) AS item WITH OFFSET AS pos"),
        ["id:INT64", "sku:STRING", "qty:INT64", "pos:INT64"]
    );
    assert_eq!(
        clean("SELECT * FROM UNNEST([1, 2, 3]) AS x WITH OFFSET"),
        ["x:INT64", "offset:INT64"]
    );
    // the fields of an unnested STRUCT are columns
    assert_eq!(
        clean("SELECT sku, qty FROM orders, UNNEST(items)"),
        ["sku:STRING", "qty:INT64"]
    );
    // a correlated path is an array to unnest
    assert_eq!(clean("SELECT t FROM orders o, o.tags AS t"), ["t:STRING"]);
    // a field path over an array of structs flattens
    assert_eq!(
        clean("SELECT s FROM orders o, UNNEST(o.items.sku) AS s"),
        ["s:STRING"]
    );
    assert_eq!(
        clean("SELECT x FROM UNNEST([STRUCT(1 AS a, 'x' AS b)]) AS x"),
        ["x:STRUCT<a INT64, b STRING>"]
    );
    assert_eq!(
        clean("SELECT tags[OFFSET(0)] AS first_tag, items[SAFE_OFFSET(1)].sku AS second_sku, ARRAY_LENGTH(tags) AS n FROM orders"),
        ["first_tag:STRING", "second_sku:STRING", "n:INT64"]
    );
    assert_eq!(clean("SELECT u FROM UNNEST(NULL) AS u"), ["u:?"]);
}

#[test]
fn star_except_and_replace() {
    assert_eq!(
        clean(
            "SELECT * EXCEPT (items, tags, meta, loc) REPLACE (amount * 2 AS amount) FROM orders"
        ),
        [
            "id:INT64",
            "cid:STRING",
            "amount:NUMERIC",
            "price:FLOAT64",
            "ts:TIMESTAMP",
            "d:DATE"
        ]
    );
    assert_eq!(
        clean("SELECT o.* EXCEPT (amount, price, ts, d, items, tags, meta, loc), c.name FROM orders o JOIN customers c ON o.cid = c.id"),
        ["id:INT64", "cid:STRING", "name:STRING"]
    );
    let r = infer("SELECT * EXCEPT (nope) FROM orders");
    assert!(r.columns.is_none());
    assert_eq!(r.findings[0].code, FindingCode::StarExceptMissing);
    let r = infer("SELECT * REPLACE (1 AS nope) FROM orders");
    assert_eq!(r.findings[0].code, FindingCode::StarExceptMissing);
    // a star over a table with no schema has an unknown width
    let r = infer("SELECT * FROM mystery");
    assert!(r.columns.is_none() && r.findings.is_empty());
}

#[test]
fn structs_arrays_and_field_access() {
    assert_eq!(
        clean("SELECT STRUCT(1 AS a, 'x' AS b) AS s, (1, 2.5) AS t, [1, 2] AS arr, ARRAY<STRING>[] AS typed, [] AS e, STRUCT<x INT64>(1) AS ts, [1, 2.5] AS mixed"),
        ["s:STRUCT<a INT64, b STRING>", "t:STRUCT<INT64, FLOAT64>", "arr:ARRAY<INT64>", "typed:ARRAY<STRING>", "e:ARRAY<INT64>", "ts:STRUCT<x INT64>", "mixed:ARRAY<FLOAT64>"]
    );
    assert_eq!(
        clean("SELECT address.city, c.address.zip, (address).city AS city2 FROM customers c"),
        ["city:STRING", "zip:STRING", "city2:STRING"]
    );
    assert_eq!(
        codes("SELECT address.nope FROM customers"),
        [FindingCode::InvalidFieldAccess]
    );
    assert_eq!(
        codes("SELECT name.x FROM customers"),
        [FindingCode::InvalidFieldAccess]
    );
    assert_eq!(clean("SELECT meta.a.b FROM orders"), ["b:JSON"]);
    assert_eq!(clean("SELECT ['a', 'b'][OFFSET(1)] AS x"), ["x:STRING"]);
}

#[test]
fn select_as_struct_value_and_range_variables() {
    assert_eq!(
        clean("SELECT (SELECT AS STRUCT 1 AS a, 'x' AS b) AS s"),
        ["s:STRUCT<a INT64, b STRING>"]
    );
    assert_eq!(
        clean("SELECT * FROM (SELECT AS VALUE STRUCT(1 AS a, 'x' AS b))"),
        ["a:INT64", "b:STRING"]
    );
    assert_eq!(clean("SELECT AS VALUE 1"), ["?:INT64"]);
    assert_eq!(
        clean("SELECT c FROM customers c"),
        ["c:STRUCT<id STRING, name STRING, dt DATETIME, vip BOOL, address STRUCT<city STRING, zip STRING>>"]
    );
    assert_eq!(
        clean("SELECT t FROM (SELECT 1 AS a, 'x' AS b) t"),
        ["t:STRUCT<a INT64, b STRING>"]
    );
}

#[test]
fn positional_set_operations() {
    assert_eq!(
        clean("SELECT id FROM orders UNION ALL SELECT price FROM orders"),
        ["id:FLOAT64"]
    );
    assert_eq!(
        clean("SELECT d FROM orders UNION ALL SELECT dt FROM customers"),
        ["d:DATETIME"]
    );
    assert_eq!(
        clean("SELECT 1 AS x UNION ALL SELECT 2.5 UNION ALL SELECT NULL"),
        ["x:FLOAT64"]
    );
    assert_eq!(
        clean("SELECT id FROM orders INTERSECT DISTINCT SELECT id FROM orders"),
        ["id:INT64"]
    );
    assert_eq!(clean("SELECT NULL AS n UNION ALL SELECT NULL"), ["n:INT64"]);
    let r = infer("SELECT id FROM orders UNION ALL SELECT cid FROM orders");
    assert_eq!(columns(&r), ["id:?"]);
    assert_eq!(r.findings[0].code, FindingCode::SetOperationType);
    assert!(
        r.findings[0].message.contains("INT64, STRING"),
        "{}",
        r.findings[0].message
    );
    assert_eq!(
        codes("SELECT ts FROM orders UNION DISTINCT SELECT dt FROM customers"),
        [FindingCode::SetOperationType]
    );
    let r = infer("SELECT 1 AS a, 2 AS b UNION ALL SELECT 3");
    assert!(r.columns.is_none());
    assert_eq!(r.findings[0].code, FindingCode::SetOperationWidth);
    // a string literal coerces to several types: not certain, so no finding
    let r = infer("SELECT 1 AS a UNION ALL SELECT 'x'");
    assert!(r.findings.is_empty());
    assert_eq!(columns(&r), ["a:?"]);
}

#[test]
fn set_operations_by_name() {
    assert_eq!(
        clean("SELECT 1 AS a, 'x' AS b UNION ALL BY NAME SELECT 'y' AS b, 2.5 AS a"),
        ["a:FLOAT64", "b:STRING"]
    );
    let strict = infer("SELECT 1 AS a UNION ALL BY NAME SELECT 2 AS b");
    assert!(strict.columns.is_none());
    assert_eq!(
        clean("SELECT 1 AS a FULL UNION ALL BY NAME SELECT 'x' AS b"),
        ["a:INT64", "b:STRING"]
    );
    assert_eq!(
        clean("SELECT 1 AS a, 2 AS c LEFT UNION ALL BY NAME SELECT 3 AS a, 'x' AS b"),
        ["a:INT64", "c:INT64"]
    );
    assert_eq!(
        clean("SELECT 1 AS a, 2 AS c UNION ALL CORRESPONDING SELECT 3.5 AS a, 'x' AS b"),
        ["a:FLOAT64"]
    );
}

#[test]
fn certain_findings() {
    assert_eq!(
        codes("SELECT nope FROM orders"),
        [FindingCode::UnknownColumn]
    );
    assert_eq!(
        codes("SELECT o.nope FROM orders o"),
        [FindingCode::UnknownColumn]
    );
    assert_eq!(
        codes("SELECT id FROM orders, customers"),
        [FindingCode::AmbiguousColumn]
    );
    assert_eq!(
        codes("WITH c AS (SELECT 1 AS a) SELECT c.b FROM c"),
        [FindingCode::UnknownColumn]
    );
    // HAVING and QUALIFY may name a select alias
    assert!(
        codes("SELECT cid, SUM(amount) AS total FROM orders GROUP BY cid HAVING total > 10")
            .is_empty()
    );
    // pseudo columns are never reported
    assert!(codes("SELECT _PARTITIONTIME AS pt FROM orders").is_empty());
    // date parts are not columns
    assert!(codes("SELECT DATE_TRUNC(d, MONTH), DATE_DIFF(d, d, DAY), TIMESTAMP_TRUNC(ts, WEEK(MONDAY)) FROM orders").is_empty());
    // a complete catalog makes a missing table a finding
    let complete = catalog().complete();
    let r = infer_query("SELECT * FROM missing_table", &complete);
    assert_eq!(r.findings[0].code, FindingCode::UnknownTable);
}

#[test]
fn unknown_is_preferred_to_wrong() {
    // nothing is guessed about a table the catalog does not know
    let r = infer("SELECT a, b + 1 AS b1, SUM(c) AS s, UPPER(d) AS u FROM mystery");
    assert!(r.findings.is_empty());
    assert_eq!(columns(&r), ["a:?", "b1:?", "s:?", "u:?"]);
    assert!(r.unknowns.iter().any(|(what, _)| what == "table mystery"));
    // a name that may come from the unknown table is not reported
    let r = infer("SELECT a FROM orders, mystery");
    assert!(r.findings.is_empty());
    assert_eq!(columns(&r), ["a:?"]);
    // an unknown function's result is unknown, and named
    let r = infer("SELECT my_func(id) AS x FROM orders");
    assert_eq!(columns(&r), ["x:?"]);
    assert!(r
        .unknowns
        .iter()
        .any(|(what, _)| what == "function my_func"));
    // literal arithmetic whose signature is not certain stays unknown
    assert_eq!(clean("SELECT amount + 1.5 AS x FROM orders"), ["x:?"]);
}

#[test]
fn functions_in_queries() {
    assert_eq!(
        clean("SELECT DATE_TRUNC(d, MONTH) AS m, EXTRACT(YEAR FROM ts) AS y, FORMAT_DATE('%Y', d) AS f, DATE_DIFF(d, d, DAY) AS dd, TIMESTAMP_TRUNC(ts, HOUR) AS th, CAST(id AS STRING) AS s, SAFE_CAST(cid AS INT64) AS i, SAFE.SUBSTR(cid, 1, 2) AS sub, IF(price > 1, amount, 0) AS cond, CASE WHEN id = 1 THEN d ELSE NULL END AS cased, COALESCE(price, 0) AS co, JSON_VALUE(meta, '$.a') AS jv, ST_X(ST_GEOGPOINT(1, 2)) AS x, CURRENT_DATE AS today, d + 1 AS tomorrow, ts - ts AS gap FROM orders"),
        ["m:DATE", "y:INT64", "f:STRING", "dd:INT64", "th:TIMESTAMP", "s:STRING", "i:INT64", "sub:STRING", "cond:NUMERIC", "cased:DATE", "co:FLOAT64", "jv:STRING", "x:FLOAT64", "today:DATE", "tomorrow:DATE", "gap:INTERVAL"]
    );
    assert_eq!(
        clean("SELECT ARRAY_FILTER(tags, t -> t != 'x') AS f, ARRAY_TRANSFORM(items, i -> i.qty * 2) AS q, ARRAY_FIND(tags, t -> t = 'a') AS found FROM orders"),
        ["f:ARRAY<STRING>", "q:ARRAY<INT64>", "found:STRING"]
    );
    assert_eq!(
        clean("SELECT WITH(a AS 1, b AS a + 1.5, b * 2) AS w"),
        ["w:FLOAT64"]
    );
    assert_eq!(
        clean("SELECT IF(vip, d, dt) AS when_ FROM customers, orders"),
        ["when_:DATETIME"]
    );
}

#[test]
fn recursive_ctes() {
    assert_eq!(
        clean("WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 10) SELECT n FROM r"),
        ["n:INT64"]
    );
    assert_eq!(
        clean("WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n * 1.5 FROM r WHERE n < 10) SELECT n FROM r"),
        ["n:?"]
    );
}

#[test]
fn pivot_and_unpivot() {
    let mut c = TypeCatalog::new();
    c.add_type_strings(
        "sales_t",
        &[
            ("product", "STRING"),
            ("quarter", "STRING"),
            ("sales", "INT64"),
        ],
    );
    c.add_type_strings(
        "wide",
        &[("product", "STRING"), ("q1", "INT64"), ("q2", "INT64")],
    );
    let r = infer_query(
        "SELECT * FROM sales_t PIVOT(SUM(sales) FOR quarter IN ('Q1', 'Q2'))",
        &c,
    );
    assert_eq!(columns(&r), ["product:STRING", "Q1:INT64", "Q2:INT64"]);
    let r = infer_query(
        "SELECT * FROM sales_t PIVOT(SUM(sales) AS total FOR quarter IN ('Q1' AS first))",
        &c,
    );
    assert_eq!(columns(&r), ["product:STRING", "total_first:INT64"]);
    let r = infer_query(
        "SELECT * FROM wide UNPIVOT(sales FOR quarter IN (q1, q2))",
        &c,
    );
    assert_eq!(
        columns(&r),
        ["product:STRING", "sales:INT64", "quarter:STRING"]
    );
}

#[test]
fn catalog_from_fields_and_models() {
    let fields = vec![
        Field {
            name: "id".into(),
            field_type: "INTEGER".into(),
            mode: "REQUIRED".into(),
            fields: vec![],
        },
        Field {
            name: "props".into(),
            field_type: "RECORD".into(),
            mode: "REPEATED".into(),
            fields: vec![Field::new("k", "STRING"), Field::new("v", "FLOAT")],
        },
    ];
    let mut c = TypeCatalog::from_fields([("p.d.events", fields.as_slice())]);
    assert_eq!(c.column_nullable("events", "id"), Some(false));
    assert_eq!(c.column_nullable("d.events", "props"), None);
    let r = infer_query("SELECT * FROM events", &c);
    assert_eq!(
        columns(&r),
        ["id:INT64", "props:ARRAY<STRUCT<k STRING, v FLOAT64>>"]
    );
    assert_eq!(r.columns.as_ref().unwrap()[0].required, Some(true));
    let r = infer_query("SELECT p.k, p.v FROM events, UNNEST(props) AS p", &c);
    assert_eq!(columns(&r), ["k:STRING", "v:FLOAT64"]);

    // an upstream model, added with its own inferred columns
    let model = infer_query("SELECT id, ARRAY_LENGTH(props) AS n FROM events", &c);
    assert!(c.add_inferred("p.d.model_a", &model));
    let r = infer_query("SELECT n + 1 AS m FROM model_a", &c);
    assert_eq!(columns(&r), ["m:INT64"]);
    assert!(!c.add_inferred("broken", &infer_query("SELECT * FROM nope", &c)));
}

#[test]
fn spellings_and_ambiguous_names() {
    let mut c = TypeCatalog::new();
    c.add_type_strings("p1.ds.t", &[("a", "INT64")]);
    c.add_type_strings("p2.ds.t", &[("a", "STRING")]);
    c.add_type_strings("p1.other.u", &[("b", "BOOL")]);
    assert!(c.lookup("t").is_none(), "two tables share the bare name");
    assert!(c.lookup("ds.t").is_none());
    assert!(c.lookup("`p1.ds.t`").is_some());
    assert!(c.lookup("u").is_some());
    assert_eq!(
        columns(&infer_query("SELECT a FROM `p2.ds.t`", &c)),
        ["a:STRING"]
    );
    assert_eq!(columns(&infer_query("SELECT a FROM t", &c)), ["a:?"]);
}

#[test]
fn user_defined_functions() {
    let mut c = catalog();
    assert!(c.add_function_sql("CREATE TEMP FUNCTION double_it(x INT64) AS (x * 2.5)"));
    assert!(c.add_function_sql("CREATE FUNCTION ds.str_len(s STRING) RETURNS INT64 AS (LENGTH(s))"));
    assert!(c.add_function_sql("CREATE TEMP FUNCTION any_fn(x ANY TYPE) AS (x)"));
    assert!(c.add_function_sql(
        "CREATE TEMP FUNCTION js(x FLOAT64) RETURNS FLOAT64 LANGUAGE js AS r'''return x'''"
    ));
    assert!(c.add_function_sql("CREATE TABLE FUNCTION ds.tvf(n INT64) RETURNS TABLE<a INT64, b STRING> AS SELECT n AS a, 'x' AS b"));
    assert!(!c.add_function_sql("SELECT 1"));
    c.add_function("upper", Some(GType::Int64)); // shadows the built-in
    let r = infer_query(
        "SELECT double_it(id) AS d2, ds.str_len(cid) AS l, any_fn(id) AS g, js(price) AS j, UPPER(cid) AS u FROM orders",
        &c,
    );
    assert_eq!(
        columns(&r),
        ["d2:FLOAT64", "l:INT64", "g:?", "j:FLOAT64", "u:INT64"]
    );
    let r = infer_query("SELECT * FROM ds.tvf(1)", &c);
    assert_eq!(columns(&r), ["a:INT64", "b:STRING"]);
    c.add_table_function("opaque", None);
    assert!(infer_query("SELECT * FROM opaque(1)", &c).columns.is_none());
}

#[test]
fn node_types_and_relations_are_kept_for_parsed_trees() {
    let statement = kumosql_sql::parse_statement(
        "SELECT o.id FROM orders o JOIN customers c ON o.cid = c.id WHERE o.price > 1",
    )
    .unwrap();
    let Statement::Query(query) = &statement else {
        panic!()
    };
    let r = infer_ast(query, &catalog());
    let SetExpr::Select(select) = &query.body else {
        panic!()
    };
    let where_clause = select.where_clause.as_ref().unwrap();
    assert_eq!(r.type_of(where_clause), Some(&GType::Bool));
    let Expr::BinaryOp { left, .. } = where_clause else {
        panic!()
    };
    assert_eq!(r.type_of(left), Some(&GType::Float64));
    let relation = r.relation_of(&select.from[0].relation).unwrap();
    assert_eq!(relation.len(), 10);
    let joined = r.relation_of(&select.from[0].joins[0].relation).unwrap();
    assert_eq!(
        joined[0],
        TypedColumn {
            name: Some("id".into()),
            ty: Some(GType::String),
            required: None
        }
    );
    // infer_statement types the query of a CREATE ... AS
    let create =
        kumosql_sql::parse_statement("CREATE TABLE ds.x AS SELECT price FROM orders").unwrap();
    assert_eq!(
        columns(&infer_statement(&create, &catalog())),
        ["price:FLOAT64"]
    );
}

#[test]
fn errors_are_reported_not_guessed() {
    let r = infer("SELECT (1");
    assert!(r.columns.is_none());
    assert!(r.error.as_deref().unwrap().starts_with("parse error"));
    for not_a_query in ["DELETE FROM orders WHERE TRUE", "SELEC x"] {
        let r = infer(not_a_query);
        assert_eq!(r.error.as_deref(), Some("not a query"), "{not_a_query}");
    }
    let deep = format!("SELECT {}1{} AS x", "(".repeat(150), ")".repeat(150));
    let r = infer(&deep);
    assert_eq!(r.error.as_deref(), Some("query too deep"));
    assert_eq!(columns(&r), ["x:?"]);
    let masked = infer("SELECT x FROM __sqlx_token_000__");
    assert!(masked.columns.is_none() && masked.error.is_some());
}

#[test]
fn complete_results() {
    let r = infer("SELECT id, items FROM orders");
    assert!(r.is_complete());
    assert!(!infer("SELECT x FROM mystery").is_complete());
    assert!(
        infer("SELECT nope FROM orders")
            .findings_with(FindingCode::UnknownColumn)
            .len()
            == 1
    );
    let _ = ty("INT64");
}
