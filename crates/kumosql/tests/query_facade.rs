//! The `Kumo` / `Query` facade: individual calls, the combined report, caching, schema context,
//! SQLX, invalid input and admission-gated optimization.

use kumosql::rewrite::VerificationStatus;
use kumosql::{Kumo, QueryError};

const SCHEMA: &str = r#"{
  "shop.orders": [
    {"name": "id", "type": "INT64", "mode": "REQUIRED"},
    {"name": "amount", "type": "NUMERIC"},
    {"name": "customer", "type": "RECORD", "fields": [{"name": "name", "type": "STRING"}]},
    {"name": "tags", "type": "STRING", "mode": "REPEATED"}
  ]
}"#;

#[test]
fn plain_sql_individual_calls() {
    let q = Kumo::new()
        .query("SELECT o.id, o.amount * 2 AS doubled FROM shop.orders AS o WHERE o.amount > 0")
        .unwrap();
    assert!(!q.is_sqlx());
    assert_eq!(q.tables(), ["shop.orders"]);
    assert_eq!(q.column_names(), ["id", "doubled"]);
    let doubled = &q.columns()[1];
    assert_eq!(doubled.sources.len(), 1);
    assert_eq!(doubled.sources.iter().next().unwrap().column, "amount");
    assert!(q.lineage().conditions.iter().any(|c| c.column == "amount"));
    assert!(q.checks().findings.is_empty());
    assert!(q.types().columns.is_some());
    let formatted = q.format().unwrap();
    assert!(formatted.sql.contains("SELECT"));
    let opt = q.optimize();
    assert_eq!(opt.status, VerificationStatus::Unchanged);
    assert!(!opt.changed());
    assert_eq!(opt.sql, q.text());
}

#[test]
fn combined_report_matches_individual_calls() {
    let kumo = Kumo::new().with_schema_text(SCHEMA).unwrap();
    let text = "SELECT id, amount FROM shop.orders WHERE 1 = 1";
    let report = kumo.analyze(text).unwrap();
    let q = kumo.query(text).unwrap();
    assert_eq!(report.lineage, *q.lineage());
    assert_eq!(report.checks.findings.len(), q.checks().findings.len());
    assert_eq!(report.types.columns, q.types().columns);
    assert_eq!(report.format.as_ref().ok(), q.format().ok());
    assert_eq!(report.optimization.sql, q.optimize().sql);
    assert!(!report.sqlx);
}

#[test]
fn analyses_are_cached_on_the_query() {
    let q = Kumo::new().query("SELECT a, b FROM d.t").unwrap();
    // Each analysis is computed once and returned from the same cached value afterwards.
    assert!(std::ptr::eq(q.ast(), q.ast()));
    assert!(std::ptr::eq(q.checks(), q.checks()));
    assert!(std::ptr::eq(q.types(), q.types()));
    assert!(std::ptr::eq(q.format().unwrap(), q.format().unwrap()));
    assert!(std::ptr::eq(q.optimize(), q.optimize()));
    assert!(std::ptr::eq(q.lineage(), q.lineage()));
}

#[test]
fn another_query_never_returns_stale_results() {
    let kumo = Kumo::new();
    let first = kumo.query("SELECT a FROM d.t").unwrap();
    // Fill every cache of the first query before creating the second.
    let _ = first.report();
    let second = kumo.query("SELECT b, c FROM d.u").unwrap();
    assert_eq!(second.tables(), ["d.u"]);
    assert_eq!(second.column_names(), ["b", "c"]);
    assert_eq!(second.types().columns.as_ref().unwrap().len(), 2);
    assert_ne!(second.format().unwrap().sql, first.format().unwrap().sql);
    // The first query is unaffected.
    assert_eq!(first.tables(), ["d.t"]);
    assert_eq!(first.column_names(), ["a"]);

    // A new schema applies to new queries only; existing queries keep their context.
    let star = "SELECT * FROM shop.orders";
    let before = kumo.query(star).unwrap();
    let with_schema = kumo.clone().with_schema_text(SCHEMA).unwrap();
    let after = with_schema.query(star).unwrap();
    assert!(before.column_names().is_empty());
    assert!(before.lineage().opaque.is_some());
    assert_eq!(after.column_names(), ["id", "amount", "customer", "tags"]);
    assert!(kumo.schema().is_empty());
}

#[test]
fn schema_context_expands_star_and_types_columns() {
    let kumo = Kumo::new().with_schema_text(SCHEMA).unwrap();
    let q = kumo
        .query("SELECT *, amount + 1 AS next_amount FROM shop.orders")
        .unwrap();
    assert_eq!(
        q.column_names(),
        ["id", "amount", "customer", "tags", "next_amount"]
    );
    assert!(q.lineage().opaque.is_none());
    let types = q.types();
    let columns = types.columns.as_ref().unwrap();
    let ty = |name: &str| {
        columns
            .iter()
            .find(|c| c.name.as_deref() == Some(name))
            .and_then(|c| c.ty.as_ref())
            .map(|t| t.to_string())
    };
    assert_eq!(ty("id").as_deref(), Some("INT64"));
    assert_eq!(ty("amount").as_deref(), Some("NUMERIC"));
    assert_eq!(ty("next_amount").as_deref(), Some("NUMERIC"));
    assert!(ty("customer").unwrap().starts_with("STRUCT"));
    assert!(ty("tags").unwrap().starts_with("ARRAY"));

    // An unknown column is a finding against the declared table.
    let bad = kumo.query("SELECT missing FROM shop.orders").unwrap();
    assert!(bad
        .types()
        .findings
        .iter()
        .any(|f| f.code == kumosql::types::FindingCode::UnknownColumn));
    assert!(bad
        .lineage()
        .unresolved
        .iter()
        .any(|c| c.contains("missing")));

    // Without the schema the same star is a reported gap, and types stay unknown.
    let bare = Kumo::new().query("SELECT * FROM shop.orders").unwrap();
    assert!(bare.lineage().opaque.is_some());
    assert!(bare.lineage().star_tables.contains("shop.orders"));
    assert!(!bare.types().is_complete());
}

#[test]
fn dataform_sqlx_keeps_blocks_and_unresolved_interpolations() {
    let sqlx = r#"config { type: "view" }
SELECT o.id, o.amount FROM ${ref("shop", "orders")} AS o WHERE o.amount > ${constants.MIN}
"#;
    let kumo = Kumo::new().with_schema_text(SCHEMA).unwrap();
    let q = kumo.query(sqlx).unwrap();
    assert!(q.is_sqlx());
    assert_eq!(q.interpolations().len(), 2);
    assert!(q.interpolations()[0].relation);
    assert_eq!(q.unresolved_sqlx(), ["${constants.MIN}"]);
    assert_eq!(q.tables(), ["shop.orders"]);
    assert_eq!(q.column_names(), ["id", "amount"]);
    // Formatting needs every interpolation's value; a computed one is refused, not guessed.
    assert_eq!(q.format(), Err(QueryError::UnsupportedSqlx));
    // Rewrites keep the SQLX and are admitted only when proven.
    let opt = q.optimize();
    assert!(!opt.changed() || opt.admission.permitted);

    let literal = r#"config { type: "view" }
select id from ${ref("shop", "orders")}
"#;
    let q = kumo.query(literal).unwrap();
    let formatted = q.format().unwrap();
    assert!(formatted.sql.starts_with("config { type: \"view\" }"));
    assert!(formatted.sql.contains(r#"${ref("shop", "orders")}"#));
    assert!(formatted.sql.contains("SELECT"));
    assert!(formatted.changed);
}

#[test]
fn invalid_input_is_an_error_without_the_input_text() {
    let secret = "SELEC credit_card_4111 FROM";
    for text in [secret, "", "SELECT 1; SELECT 2"] {
        let err = Kumo::new().query(text).unwrap_err();
        assert_eq!(err, QueryError::InvalidQuery);
        assert!(!err.to_string().contains("credit_card"));
        assert!(!format!("{err:?}").contains("credit_card"));
    }
    let err = Kumo::new()
        .with_schema_text("not a schema credit_card_4111")
        .unwrap_err();
    assert_eq!(err, QueryError::InvalidSchema);
    assert!(!err.to_string().contains("credit_card"));
}

#[test]
fn a_scoped_rewrite_is_reported_but_never_applied() {
    // Dropping `WHERE 1 = 1` is proven only for inputs on which `a / b` does not fail.
    let text = "SELECT a / b AS r FROM t WHERE 1 = 1";
    let q = Kumo::new().query(text).unwrap();
    let opt = q.optimize();
    assert!(opt.refused());
    assert!(!opt.changed());
    assert_eq!(opt.sql, text);
    assert_ne!(opt.status, VerificationStatus::Proven);
    assert!(opt
        .admission
        .reasons
        .iter()
        .any(|r| r.code == kumosql::rewrite::AdmissionCode::OutOfScope));
    assert!(opt.steps.iter().any(|s| s.changes > 0));

    // The same rule is admitted when the proof is unconditional.
    let text = "SELECT a FROM t WHERE 1 = 1";
    let opt = Kumo::new().query(text).unwrap().optimize().clone();
    assert!(opt.admission.permitted, "{:?}", opt.admission);
    assert!(opt.changed());
    assert!(!opt.sql.contains("1 = 1"));
}

#[test]
fn queries_can_move_between_threads() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<kumosql::Query>();
    assert_send_sync::<Kumo>();
    let q = Kumo::new().query("SELECT a FROM d.t").unwrap();
    let handle = std::thread::spawn(move || q.optimize().sql.clone());
    assert_eq!(handle.join().unwrap(), "SELECT a FROM d.t");
}

#[test]
fn an_unchanged_query_is_not_refused() {
    let opt = Kumo::new()
        .query("SELECT a FROM d.t")
        .unwrap()
        .optimize()
        .clone();
    assert_eq!(opt.status, VerificationStatus::Unchanged);
    assert!(!opt.changed());
    assert!(!opt.refused(), "{:?}", opt.admission);
}
