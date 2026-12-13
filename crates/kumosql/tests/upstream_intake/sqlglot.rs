//! SQLGlot intake (#313): focused offline checks for the shortlisted SQLGlot fixes.
//!
//! The review `fixtures/upstream_intake/reviews/sqlglot-v30.35.0-v30.40.0.json` records one
//! decision per fix. Four fixes are accepted pairs under `cases/` and replay with the other intake
//! cases. The rest are observed here, through the public `kumosql` APIs, because they concern
//! parse acceptance, printing, name resolution, lineage, inferred types or an analysis error
//! rather than two valid queries with different results. The accepted pairs also get their
//! controls and near misses here. Each test names its candidate id, which the intake test
//! checks against the review's `covered_by`.
//!
//! The expected answers come from BigQuery's documented semantics, not from SQLGlot or KumoSQL.
//! `sqlglot_compare.py` next to this file prints SQLGlot's answers for the same probes at the
//! two pinned versions; it needs Python and is never run by `cargo test`.
//!
//! Some checks record a KumoSQL gap as it stands at the review (`gap:` in the message). When one
//! fails because KumoSQL improved, update the review's follow-up and the check.

use kumosql::eval::{evaluate, Database, EvalOptions, Table, Value};
use kumosql::pipeline::lineage::{Catalog, TracedQuery};
use kumosql::pipeline::{ColumnRef, Pipeline, SourceSchema};
use kumosql::prover::{
    prove_equivalent, EquivalenceStatus, ProveOptions, ProverSchema, TableSchema,
};
use kumosql::sql::ast::TableName;
use kumosql::types::{infer_query, run_static_checks, StaticCheckContext, TypeCatalog};

// ------------------------------------------------------------------------------------------
// the synthetic schema and helpers over the public APIs

/// Tables, columns and BigQuery types. A trailing `!` marks a REQUIRED (NOT NULL) column.
const SHOP: &[(&str, &[(&str, &str)])] = &[
    (
        "shop.orders",
        &[
            ("order_id", "INT64"),
            ("customer_id", "INT64"),
            ("quantity", "INT64"),
            ("order_date", "DATE"),
            ("is_gift", "BOOL!"),
        ],
    ),
    (
        "shop.customers",
        &[("customer_id", "INT64"), ("email", "STRING")],
    ),
    (
        "shop.refunds",
        &[("order_id", "INT64"), ("amount", "INT64")],
    ),
    (
        "shop.events",
        &[("payload", "JSON"), ("price", "NUMERIC"), ("day", "DATE")],
    ),
];

fn type_catalog() -> TypeCatalog {
    let mut c = TypeCatalog::new().complete();
    for (table, columns) in SHOP {
        c.add_table_with_nullability(
            table,
            columns
                .iter()
                .map(|(name, ty)| {
                    let required = ty.ends_with('!');
                    let ty = kumosql::types::GType::parse(ty.trim_end_matches('!'));
                    (name.to_string(), ty, Some(!required))
                })
                .collect(),
        );
    }
    c
}

/// `(name, type, required)` of every output column, `?` for an unknown type.
fn typed(sql: &str) -> Vec<(String, String, Option<bool>)> {
    let r = infer_query(sql, &type_catalog());
    assert!(r.error.is_none(), "{sql}: {:?}", r.error);
    assert!(r.findings.is_empty(), "{sql}: {:?}", r.findings);
    r.columns
        .unwrap_or_else(|| panic!("{sql}: no output columns"))
        .into_iter()
        .map(|c| {
            (
                c.name.unwrap_or_default(),
                c.ty.map_or("?".to_string(), |t| t.to_string()),
                c.required,
            )
        })
        .collect()
}

fn types_of(sql: &str) -> Vec<String> {
    typed(sql).into_iter().map(|(_, ty, _)| ty).collect()
}

struct Shop;

impl Catalog for Shop {
    fn resolve(&self, table: &TableName) -> Option<String> {
        let key = table.dotted().to_lowercase();
        SHOP.iter().any(|(t, _)| *t == key).then_some(key)
    }

    fn columns(&self, key: &str) -> Option<Vec<String>> {
        SHOP.iter()
            .find(|(t, _)| *t == key)
            .map(|(_, cols)| cols.iter().map(|(c, _)| c.to_string()).collect())
    }
}

fn trace(sql: &str) -> TracedQuery {
    kumosql::pipeline::trace_query_sql(sql, &Shop, None).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn refs(set: impl IntoIterator<Item = ColumnRef>) -> Vec<String> {
    set.into_iter().map(|c| c.to_string()).collect()
}

/// The value sources of every output column, by name.
fn lineage(sql: &str) -> Vec<(String, Vec<String>)> {
    let t = trace(sql);
    assert!(
        t.opaque.is_none() && t.unresolved.is_empty(),
        "{sql}: {t:?}"
    );
    t.columns
        .iter()
        .map(|c| {
            assert!(c.unknown.is_none(), "{sql}: {c:?}");
            (c.name.clone(), refs(c.sources.iter().cloned()))
        })
        .collect()
}

/// Parse, print, reparse and print again: the text must be stable and keep `kept`. The
/// formatter's output must reparse to the same query.
fn round_trip(sql: &str, kept: &[&str]) -> String {
    let q = kumosql::sql::parse_query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let printed = kumosql::sql::printer::query_to_sql_compact(&q);
    let again = kumosql::sql::parse_query(&printed)
        .unwrap_or_else(|e| panic!("{printed}: does not reparse: {e}"));
    assert_eq!(kumosql::sql::printer::query_to_sql_compact(&again), printed);
    for k in kept {
        assert!(
            printed.contains(k),
            "{sql} printed as {printed}, without {k}"
        );
    }
    let formatted = kumosql::sql::format_sql(sql, &Default::default())
        .unwrap_or_else(|e| panic!("{sql}: does not format: {e}"));
    let reread = kumosql::sql::parse_query(&formatted)
        .unwrap_or_else(|e| panic!("{formatted}: does not reparse: {e}"));
    assert_eq!(
        kumosql::sql::printer::query_to_sql_compact(&reread),
        printed,
        "formatting changed the query: {formatted}"
    );
    printed
}

/// A table to load: name, `(column, type)` pairs and rows.
type Rows<'a> = (&'a str, &'a [(&'a str, &'a str)], Vec<Vec<Value>>);

fn database(tables: &[Rows<'_>]) -> Database {
    let mut db = Database::new();
    for (name, columns, rows) in tables {
        let t = Table::with_types(columns, rows.clone()).unwrap();
        db.add(name, t);
    }
    db
}

fn eval(sql: &str, db: &Database) -> Vec<Vec<Value>> {
    evaluate(sql, db, &EvalOptions::default())
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
        .rows
}

fn eval_text(sql: &str, db: &Database) -> Vec<Vec<String>> {
    eval(sql, db)
        .into_iter()
        .map(|row| row.iter().map(|v| format!("{v:?}")).collect())
        .collect()
}

fn prove(left: &str, right: &str) -> EquivalenceStatus {
    prove_equivalent(left, right, &ProveOptions::default()).status
}

fn int(v: i64) -> Value {
    Value::Int64(v)
}

// ------------------------------------------------------------------------------------------
// optimizer: controls and near misses of the accepted pairs, and the excluded rewrites

/// Candidate sqlglot-9349.
#[test]
fn sqlglot_9349_bound_merges_that_keep_the_rows_are_proved() {
    // The accepted pair refutes AND-merging into the inclusive bound. These are the sound forms
    // from the upstream fixture, written on a one-column table so no accepted pair is repeated.
    for (left, right) in [
        (
            "SELECT a FROM t WHERE 5 >= a AND a < 5",
            "SELECT a FROM t WHERE a < 5",
        ),
        (
            "SELECT a FROM t WHERE 5 >= a OR a < 5",
            "SELECT a FROM t WHERE a <= 5",
        ),
        (
            "SELECT a FROM t WHERE 1 <= a AND a > 1",
            "SELECT a FROM t WHERE a > 1",
        ),
        (
            "SELECT a FROM t WHERE NOT a > 1.5 AND a < 1.5",
            "SELECT a FROM t WHERE a < 1.5",
        ),
    ] {
        assert_eq!(
            prove(left, right),
            EquivalenceStatus::Proven,
            "{left} | {right}"
        );
    }
    // the near miss under OR: the strict bound is not the union
    assert_eq!(
        prove(
            "SELECT a FROM t WHERE 5 >= a OR a < 5",
            "SELECT a FROM t WHERE a < 5"
        ),
        EquivalenceStatus::NotEquivalent
    );
}

/// Candidate sqlglot-9403.
#[test]
fn sqlglot_9403_interval_sums_keep_their_grouping() {
    // BigQuery: DATE + INTERVAL is a DATETIME, and month arithmetic clamps to the month end.
    let grouped = "SELECT DATE '2024-01-31' + (INTERVAL 1 MONTH + INTERVAL 1 MONTH) AS due";
    let regrouped = "SELECT DATE '2024-01-31' + INTERVAL 1 MONTH + INTERVAL 1 MONTH AS due";
    round_trip(grouped, &["(INTERVAL 1 MONTH + INTERVAL 1 MONTH)"]);
    let flat = round_trip(regrouped, &[]);
    assert!(!flat.contains('('), "{flat}");
    assert_eq!(types_of(grouped), ["DATETIME"]);
    assert_eq!(types_of(regrouped), ["DATETIME"]);
    let db = Database::new();
    assert_eq!(eval_text(grouped, &db), [["Datetime(2024-03-31T00:00:00)"]]);
    assert_eq!(
        eval_text(regrouped, &db),
        [["Datetime(2024-03-29T00:00:00)"]]
    );
    // Day arithmetic is associative, the control of the accepted month pair. gap: the prover
    // answers unknown for both; a refutation of the month pair is a review follow-up.
    for unit in ["DAY", "MONTH"] {
        let status = prove(
            &format!("SELECT DATE_ADD(DATE_ADD(day, INTERVAL 1 {unit}), INTERVAL 1 {unit}) AS d FROM shop.events"),
            &format!("SELECT DATE_ADD(day, INTERVAL 2 {unit}) AS d FROM shop.events"),
        );
        assert_eq!(
            status,
            EquivalenceStatus::Unknown,
            "gap: {unit} now {status:?}"
        );
    }
}

/// Candidate sqlglot-9542: the inferred nullability and the inner-join control of the pair.
#[test]
fn sqlglot_9542_outer_join_columns_are_not_required() {
    // is_gift is REQUIRED in the table. The padded side of a LEFT JOIN can be NULL, so no
    // engine may call it required. KumoSQL marks only literals and COUNT required and forgets
    // column facts below an outer join, so both columns are not known (incomplete, not wrong).
    let cols = typed(
        "SELECT o.is_gift AS kept, p.is_gift AS padded FROM shop.orders AS o \
         LEFT JOIN shop.orders AS p ON p.order_id = o.order_id",
    );
    assert_eq!(
        cols,
        [
            ("kept".to_string(), "BOOL".to_string(), None),
            ("padded".to_string(), "BOOL".to_string(), None)
        ]
    );
    // the inner-join control of the accepted pair: with the NOT NULL fact the tautology is TRUE
    // on every joined row, so dropping it is sound. Without the fact it is not.
    let left = "SELECT c.customer_id FROM shop.customers AS c JOIN shop.orders AS o \
                ON o.customer_id = c.customer_id WHERE o.is_gift OR NOT o.is_gift";
    let right = "SELECT c.customer_id FROM shop.customers AS c JOIN shop.orders AS o \
                 ON o.customer_id = c.customer_id";
    let facts = ProverSchema::new()
        .with_table(
            "shop.orders",
            TableSchema::new(["order_id", "customer_id", "is_gift"]).with_not_null(["is_gift"]),
        )
        .with_table("shop.customers", TableSchema::new(["customer_id"]));
    let with_facts = prove_equivalent(
        left,
        right,
        &ProveOptions {
            schema: Some(facts),
            ..ProveOptions::default()
        },
    );
    assert_eq!(
        with_facts.status,
        EquivalenceStatus::Proven,
        "{with_facts:?}"
    );
    assert_eq!(prove(left, right), EquivalenceStatus::NotEquivalent);
}

/// Candidate sqlglot-9314.
#[test]
fn sqlglot_9314_hoisting_into_max_is_refused_by_bigquery() {
    // SQLGlot 30.35.0 hoisted the scalar subquery into a CROSS JOIN and wrapped it in MAX()
    // because it took the window function for an aggregate. BigQuery refuses the result: the
    // select is aggregated and order_id is neither grouped nor aggregated.
    let original =
        "SELECT o.order_id, o.order_id + (SELECT MAX(r.amount) FROM shop.refunds AS r) AS c, \
                    RANK() OVER (ORDER BY o.order_id) AS rk FROM shop.orders AS o";
    let wrapped = "SELECT o.order_id, o.order_id + MAX(v.m) AS c, RANK() OVER (ORDER BY o.order_id) AS rk \
                   FROM shop.orders AS o CROSS JOIN (SELECT MAX(r.amount) AS m FROM shop.refunds AS r) AS v";
    let fixed = "SELECT o.order_id, o.order_id + v.m AS c, RANK() OVER (ORDER BY o.order_id) AS rk \
                 FROM shop.orders AS o CROSS JOIN (SELECT MAX(r.amount) AS m FROM shop.refunds AS r) AS v";
    let db = database(&[
        (
            "shop.orders",
            &[("order_id", "INT64")],
            vec![vec![int(1)], vec![int(2)]],
        ),
        (
            "shop.refunds",
            &[("order_id", "INT64"), ("amount", "INT64")],
            vec![vec![int(1), int(10)]],
        ),
    ]);
    // the fixed rewrite: a one-row aggregate joined in keeps every row and value
    let want = [vec![int(1), int(11), int(1)], vec![int(2), int(12), int(2)]];
    assert_eq!(eval(original, &db), want);
    assert_eq!(eval(fixed, &db), want);
    assert_ne!(prove(original, fixed), EquivalenceStatus::NotEquivalent);
    // the wrapped rewrite: kumosql-eval refuses it as BigQuery does
    let refused = evaluate(wrapped, &db, &EvalOptions::default());
    let why = format!("{refused:?}");
    assert!(
        why.contains("neither grouped nor aggregated"),
        "kumosql-eval: {why}"
    );
    assert_ne!(prove(original, wrapped), EquivalenceStatus::Proven);
    // gap: type inference and the static checks do not report the ungrouped column
    assert_eq!(types_of(wrapped), ["INT64", "INT64", "INT64"]);
    assert!(run_static_checks(wrapped, &StaticCheckContext::new())
        .findings
        .is_empty());
}

/// Candidate sqlglot-9355.
#[test]
fn sqlglot_9355_a_pushed_down_random_filter_is_never_proved() {
    let kept = "SELECT r FROM (SELECT RAND() AS r FROM shop.orders) WHERE r < 0.5";
    let copied = "SELECT RAND() AS r FROM shop.orders WHERE RAND() < 0.5";
    assert_ne!(prove(kept, copied), EquivalenceStatus::Proven);
    // the property the left keeps: every returned value passed the filter
    let rows: Vec<Vec<Value>> = (0..64).map(|i| vec![int(i)]).collect();
    let db = database(&[("shop.orders", &[("order_id", "INT64")], rows)]);
    for row in eval(kept, &db) {
        match row[0] {
            Value::Float64(r) => assert!(r < 0.5, "{r}"),
            ref other => panic!("{other:?}"),
        }
    }
}

// ------------------------------------------------------------------------------------------
// syntax: acceptance, printing and reparse

/// Candidate sqlglot-9566.
#[test]
fn sqlglot_9566_a_column_list_on_a_subquery_alias_is_not_bigquery() {
    assert!(kumosql::sql::parse_query("SELECT a FROM (SELECT 1 AS x, 2 AS y) AS c(a, b)").is_err());
    // the spelling SQLGlot 30.40.0 writes for BigQuery
    let pushed = "SELECT a FROM (SELECT 1 AS a, 2 AS b) AS c";
    round_trip(pushed, &["AS c"]);
    assert_eq!(types_of(pushed), ["INT64"]);
    assert_eq!(eval(pushed, &Database::new()), [vec![int(1)]]);
    assert_eq!(lineage(pushed), [("a".to_string(), vec![])]);
}

/// Candidate sqlglot-9501.
#[test]
fn sqlglot_9501_a_select_without_from_cannot_filter_in_bigquery() {
    // BigQuery refuses each of these ("Query without FROM clause cannot have a WHERE clause",
    // and likewise GROUP BY, ORDER BY, SELECT DISTINCT and aggregates, as the error table of
    // tobymao/sqlglot#9501 records); other dialects accept them, which is why SQLGlot 30.38.0
    // adds FROM (SELECT 1) when it writes BigQuery. Not re-checked on BigQuery here.
    let refused_by_bigquery = [
        "SELECT CAST(NULL AS STRING) AS cat WHERE FALSE",
        "SELECT 1 AS n GROUP BY 1",
        "SELECT 1 AS n ORDER BY n",
        "SELECT DISTINCT 1 AS n",
        "SELECT COUNT(*) AS n",
    ];
    for sql in refused_by_bigquery {
        // gap: KumoSQL accepts every one of them, in each API
        round_trip(sql, &[]);
        let t = infer_query(sql, &type_catalog());
        assert!(
            t.error.is_none() && t.findings.is_empty(),
            "gap closed? {sql}: {t:?}"
        );
        assert!(
            run_static_checks(sql, &StaticCheckContext::new())
                .findings
                .is_empty(),
            "gap closed? {sql}"
        );
        assert!(
            evaluate(sql, &Database::new(), &EvalOptions::default()).is_ok(),
            "gap closed? {sql}"
        );
    }
    // the single-row source is valid BigQuery and returns the same rows
    let sourced = "SELECT CAST(NULL AS STRING) AS cat FROM (SELECT 1) WHERE FALSE";
    round_trip(sourced, &["FROM (SELECT 1)"]);
    assert!(eval(sourced, &Database::new()).is_empty());
    // a plain FROM-less SELECT is valid and yields one row
    assert_eq!(eval("SELECT 1 AS n", &Database::new()), [vec![int(1)]]);
    // the prover does not prove the refused query equal to the valid one
    assert_eq!(
        prove(refused_by_bigquery[0], sourced),
        EquivalenceStatus::Unknown
    );
}

/// Candidate sqlglot-9483.
#[test]
fn sqlglot_9483_div_keeps_its_operands_grouped() {
    let sql = "SELECT DIV(7 - 1, 2) AS a, 12 * DIV(5, 2) AS b";
    round_trip(sql, &["DIV(7 - 1, 2)", "12 * DIV(5, 2)"]);
    assert_eq!(types_of(sql), ["INT64", "INT64"]);
    let db = Database::new();
    assert_eq!(eval(sql, &db), [vec![int(3), int(24)]]);
    // the groupings SQLGlot 30.37.0 wrote for DuckDB, in BigQuery terms
    assert_eq!(
        eval("SELECT 7 - DIV(1, 2) AS a, DIV(12 * 5, 2) AS b", &db),
        [vec![int(7), int(30)]]
    );
}

// ------------------------------------------------------------------------------------------
// name resolution and lineage

/// Candidate sqlglot-9502.
#[test]
fn sqlglot_9502_a_parenthesized_query_exposes_its_inner_columns() {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    for (sql, sources) in [
        (
            "(SELECT order_id FROM shop.orders)",
            s(&["shop.orders.order_id"]),
        ),
        (
            "(WITH c AS (SELECT order_id FROM shop.orders) SELECT order_id FROM c)",
            s(&["shop.orders.order_id"]),
        ),
        (
            "(SELECT order_id FROM shop.orders) UNION ALL (SELECT order_id FROM shop.refunds)",
            s(&["shop.orders.order_id", "shop.refunds.order_id"]),
        ),
    ] {
        round_trip(sql, &[]);
        assert_eq!(lineage(sql), [("order_id".to_string(), sources)], "{sql}");
        assert_eq!(types_of(sql), ["INT64"]);
    }
    // the near miss SQLGlot 30.35.0 got wrong: the ORDER BY subquery decides order only. It is
    // a table the query reads and a condition, never a source of the value.
    let sorted =
        "((SELECT order_id FROM shop.orders)) ORDER BY (SELECT MAX(amount) FROM shop.refunds)";
    round_trip(sorted, &[]);
    assert_eq!(
        lineage(sorted),
        [(
            "order_id".to_string(),
            vec!["shop.orders.order_id".to_string()]
        )]
    );
    let t = trace(sorted);
    let tables: Vec<&str> = t.tables.iter().map(|r| r.key.as_str()).collect();
    assert_eq!(tables, ["shop.orders", "shop.refunds"]);
    assert_eq!(refs(t.conditions.iter().cloned()), ["shop.refunds.amount"]);
    // the same split through a pipeline: a scheduling dependency, not a column read of the value
    let schema: SourceSchema = SHOP
        .iter()
        .map(|(t, cols)| {
            (
                t.to_string(),
                cols.iter()
                    .map(|(c, ty)| (c.to_string(), ty.trim_end_matches('!').to_string()))
                    .collect(),
            )
        })
        .collect();
    let p = Pipeline::from_queries([("mart.sorted", sorted)], Some(schema));
    let upstream = p.upstream().get("mart.sorted").cloned().unwrap_or_default();
    assert!(upstream.contains("shop.refunds"), "{upstream:?}");
    let column = p.trace_column(&ColumnRef::new("mart.sorted", "order_id"));
    assert!(column.complete(), "{column:?}");
    assert_eq!(refs(column.sources), ["shop.orders.order_id"]);
}

/// Candidate sqlglot-9450.
#[test]
fn sqlglot_9450_a_subquery_inside_in_unnest_is_resolved() {
    let sql = "SELECT order_id FROM shop.orders \
               WHERE customer_id IN UNNEST((SELECT ARRAY_AGG(customer_id) FROM shop.customers))";
    round_trip(sql, &["IN UNNEST(("]);
    assert_eq!(types_of(sql), ["INT64"]);
    assert_eq!(
        lineage(sql),
        [(
            "order_id".to_string(),
            vec!["shop.orders.order_id".to_string()]
        )]
    );
    let t = trace(sql);
    assert_eq!(
        refs(t.conditions.iter().cloned()),
        ["shop.customers.customer_id", "shop.orders.customer_id"]
    );
    let tables: Vec<&str> = t.tables.iter().map(|r| r.key.as_str()).collect();
    assert_eq!(tables, ["shop.orders", "shop.customers"]);
    let db = database(&[
        (
            "shop.orders",
            &[("order_id", "INT64"), ("customer_id", "INT64")],
            vec![vec![int(10), int(1)], vec![int(11), int(2)]],
        ),
        (
            "shop.customers",
            &[("customer_id", "INT64")],
            vec![vec![int(2)]],
        ),
    ]);
    assert_eq!(eval(sql, &db), [vec![int(11)]]);
    // a correlated array subquery as a value: its column is the source, the key a condition
    let projected = "SELECT (SELECT ARRAY_AGG(r.amount) FROM shop.refunds AS r \
                     WHERE r.order_id = o.order_id) AS amounts FROM shop.orders AS o";
    round_trip(projected, &[]);
    assert_eq!(types_of(projected), ["ARRAY<INT64>"]);
    assert_eq!(
        lineage(projected),
        [(
            "amounts".to_string(),
            vec!["shop.refunds.amount".to_string()]
        )]
    );
    assert_eq!(
        refs(trace(projected).conditions.iter().cloned()),
        ["shop.orders.order_id", "shop.refunds.order_id"]
    );
}

/// Candidate sqlglot-9426.
#[test]
fn sqlglot_9426_star_after_using_keeps_a_later_same_named_column() {
    // BigQuery expands * after `JOIN ... USING (order_id)` to the merged key, the remaining
    // columns of each joined table, then every column of the later table, its own order_id too.
    let sql = "SELECT * FROM shop.orders JOIN shop.refunds USING (order_id) \
               JOIN shop.refunds AS later ON later.order_id = orders.quantity";
    round_trip(sql, &["USING (order_id)"]);
    let names: Vec<String> = typed(sql).into_iter().map(|(n, _, _)| n).collect();
    assert_eq!(
        names,
        [
            "order_id",
            "customer_id",
            "quantity",
            "order_date",
            "is_gift",
            "amount",
            "order_id",
            "amount"
        ]
    );
    // gap, the upstream defect itself: the lineage tracer keeps the later table's repeated
    // amount but drops its order_id, the column named like the merged key. Its value is read
    // only as a join condition. SQLGlot 30.35.0 dropped the same column; 30.37.0 keeps it.
    let t = trace(sql);
    let traced: Vec<(&str, Vec<String>)> = t
        .columns
        .iter()
        .map(|c| (c.name.as_str(), refs(c.sources.iter().cloned())))
        .collect();
    let one = |c: &str| vec![c.to_string()];
    assert_eq!(
        traced,
        [
            ("order_id", one("shop.orders.order_id")),
            ("customer_id", one("shop.orders.customer_id")),
            ("quantity", one("shop.orders.quantity")),
            ("order_date", one("shop.orders.order_date")),
            ("is_gift", one("shop.orders.is_gift")),
            ("amount", one("shop.refunds.amount")),
            ("amount", one("shop.refunds.amount")),
        ],
        "gap closed? update the sqlglot-9426 follow-up"
    );
    assert!(t
        .conditions
        .contains(&ColumnRef::new("shop.refunds", "order_id")));
}

// ------------------------------------------------------------------------------------------
// inferred types

/// Candidate sqlglot-9348.
#[test]
fn sqlglot_9348_json_field_and_subscript_access_are_json() {
    let sql = "SELECT payload.status AS a, payload['status'] AS b, CAST(NULL AS JSON).meta AS c \
               FROM shop.events";
    round_trip(sql, &["payload['status']"]);
    assert_eq!(types_of(sql), ["JSON", "JSON", "JSON"]);
    // the near miss: a STRUCT has only the fields it declares
    let r = infer_query("SELECT STRUCT(1 AS a).b AS v", &type_catalog());
    assert!(
        !r.findings_with(kumosql::types::FindingCode::InvalidFieldAccess)
            .is_empty(),
        "{r:?}"
    );
}

/// Candidate sqlglot-9423.
#[test]
fn sqlglot_9423_numeric_with_a_fractional_literal_is_never_float64() {
    // GoogleSQL coerces a floating-point literal to NUMERIC, so NUMERIC / 0.25 is NUMERIC
    // (SQLGlot 30.35.0 said FLOAT64, 30.37.0 NUMERIC). gap: KumoSQL leaves it unknown.
    let sql = "SELECT price / 0.25 AS a, CAST(1 AS NUMERIC) / 0.264172 AS b, price * 1.5 AS c \
               FROM shop.events";
    round_trip(sql, &[]);
    let types = types_of(sql);
    assert!(!types.iter().any(|t| t == "FLOAT64"), "{types:?}");
    assert_eq!(types, ["?", "?", "?"], "gap closed? {types:?}");
    // KumoSQL's own coercion table already says so; only the arithmetic does not use it
    let numeric = kumosql::types::GType::parse("NUMERIC").unwrap();
    assert!(kumosql::types::literal_can_coerce(
        kumosql::types::LiteralKind::Float,
        &numeric
    ));
    // controls: an integer literal coerces too, and a FLOAT64 column keeps FLOAT64
    assert_eq!(
        types_of("SELECT price / 2 AS a, CAST(1 AS FLOAT64) / 0.25 AS b FROM shop.events"),
        ["NUMERIC", "FLOAT64"]
    );
}

/// Candidate sqlglot-9480.
#[test]
fn sqlglot_9480_a_date_plus_hours_is_a_datetime() {
    let sql = "SELECT DATE '2024-01-31' + INTERVAL 12 HOUR AS cutoff";
    round_trip(sql, &["INTERVAL 12 HOUR"]);
    assert_eq!(types_of(sql), ["DATETIME"]);
    assert_eq!(
        eval_text(sql, &Database::new()),
        [["Datetime(2024-01-31T12:00:00)"]]
    );
    // the filter of the upstream report keeps the morning row
    let filter = "SELECT day FROM shop.events \
                  WHERE CAST(day AS DATETIME) + INTERVAL 6 HOUR < DATE '2024-01-31' + INTERVAL 12 HOUR";
    let date = |s: &str| Value::Date(kumosql::eval::datetime::parse_date(s).unwrap());
    let db = database(&[(
        "shop.events",
        &[("day", "DATE")],
        vec![vec![date("2024-01-31")], vec![date("2024-02-01")]],
    )]);
    assert_eq!(eval(filter, &db), [vec![date("2024-01-31")]]);
}
