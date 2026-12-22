//! One synthetic model through each SQL text entry point.
use kumosql_sql::{Query, TableName};
use kumosql_types::partition_pruning::{self, Partitioning};
use kumosql_types::ratio_check::{self, LineageHop, RatioContext};
use kumosql_types::{
    check_operands_sql, infer_query, qualify_sql, run_static_checks, GType, StaticCheckContext,
    TypeCatalog,
};

const MODEL: &str = r#"config { type: "incremental", name: "prior", description: "synthetic π" }
js { const marker = "private_js_marker"; }
pre_operations { DECLARE before_run INT64 DEFAULT 1; }
WITH recent AS (
  SELECT amount, units, code FROM ${ref("raw", "events")}
), clash AS (SELECT *, 1 AS code FROM recent)
SELECT SUM(amount / units) AS metric -- keep ${ignored}
FROM recent AS r
JOIN ${self()} AS s ON r.code = s.id
${when(incremental(), `WHERE s.id > (SELECT MAX(id) FROM ${self()})`)}
post_operations { SELECT "unchanged"; }
"#;

fn catalog() -> TypeCatalog {
    let mut catalog = TypeCatalog::new().complete();
    catalog.add_type_strings(
        "raw.events",
        &[("amount", "INT64"), ("units", "INT64"), ("code", "STRING")],
    );
    catalog.add_type_strings("prior", &[("id", "INT64")]);
    catalog
}

struct NoProject;
impl RatioContext for NoProject {
    fn resolve(&self, table: &TableName) -> Option<String> {
        clean(table);
        None
    }
    fn is_model(&self, _: &str) -> bool {
        false
    }
    fn parsed(&self, _: &str) -> Option<&Query> {
        None
    }
    fn columns(&self, _: &str) -> Option<Vec<String>> {
        None
    }
    fn hop(&self, _: &str, _: &str) -> Option<LineageHop> {
        None
    }
}

fn clean(value: &impl std::fmt::Debug) {
    let shown = format!("{value:?}");
    for excluded in ["__sqlx_", "private_js_marker", "incremental()", "MAX(id)"] {
        assert!(!shown.contains(excluded), "{shown}");
    }
}

#[test]
fn same_sqlx_model_across_analyses() {
    let catalog = catalog();
    let result = infer_query(MODEL, &catalog);
    clean(&result);
    assert!(result.error.is_none(), "{result:?}");
    assert_eq!(result.columns.as_ref().unwrap()[0].ty, Some(GType::Float64));

    let (typed, operands) = check_operands_sql(MODEL, &catalog).unwrap();
    clean(&typed);
    clean(&operands);
    assert!(typed.error.is_none());
    assert!(!operands.findings.is_empty(), "{operands:?}");

    let checks = run_static_checks(MODEL, &StaticCheckContext::from_catalog(&catalog));
    clean(&checks);
    assert_eq!(checks.of("duplicate_column").len(), 1, "{checks:?}");

    let pruning = partition_pruning::check_sql(MODEL, &|name| {
        assert!(matches!(name, "raw.events" | "prior"), "{name}");
        (name == "raw.events").then(|| Partitioning {
            require_filter: Some(true),
            ..Partitioning::new("event_day", Some("DATE"))
        })
    })
    .unwrap();
    clean(&pruning);
    assert_eq!(pruning.0.len(), 1, "{pruning:?}");
    assert_eq!(pruning.0[0].rule, "no_filter");

    let ratios = ratio_check::check_sql(MODEL, &NoProject).unwrap();
    clean(&ratios);
    assert_eq!(ratios.findings.len(), 1, "{ratios:?}");

    let qualified = qualify_sql(MODEL, &catalog).unwrap();
    clean(&qualified.report);
    assert_eq!(
        qualified.sql,
        MODEL.replace("amount / units", "r.amount / r.units")
    );
    assert_eq!(
        qualify_sql(&qualified.sql, &catalog).unwrap().sql,
        qualified.sql
    );
}

#[test]
fn literal_references_resolve_and_edits_follow_the_original_bytes() {
    let sql = "\u{feff}config { type: 'table' }\r\njs { const note = 'π'; }\r\n\
               SELECT amount, amount FROM ${resolve('raw', 'events')} e JOIN ${ref('prior')} p \
               ON e.units = p.id WHERE ${when(flag, 'amount > 0 AND')} units > 1";
    let qualified = qualify_sql(sql, &catalog()).unwrap();
    assert_eq!(
        qualified.sql,
        sql.replace("amount, amount", "e.amount, e.amount")
            .replace(" units > 1", " e.units > 1")
    );
    assert_eq!(qualified.report.qualified.len(), 3);
}

#[test]
fn dynamic_values_and_unknown_self_are_not_certain_errors() {
    let sql = "SELECT 1 AS known_value, ${private_js_marker()} AS x FROM ${self()}";
    let result = infer_query(sql, &catalog());
    clean(&result);
    assert!(
        result.error.is_none() && result.findings.is_empty(),
        "{result:?}"
    );
    let columns = result.columns.unwrap();
    assert_eq!(columns[0].ty, Some(GType::Int64));
    assert_eq!(columns[1].ty, None);
    assert_eq!(qualify_sql(sql, &catalog()).unwrap().sql, sql);
}

#[test]
fn malformed_sqlx_fails_without_exposing_source() {
    for bad in [
        "config { private_js_marker",
        "SELECT * FROM ${ref('private_js_marker')",
    ] {
        let typed = infer_query(bad, &catalog());
        clean(&typed);
        assert!(typed.error.is_some());
        clean(&qualify_sql(bad, &catalog()).unwrap_err());
        clean(&check_operands_sql(bad, &catalog()).unwrap_err());
        clean(&ratio_check::check_sql(bad, &NoProject).unwrap_err());
        clean(&partition_pruning::check_sql(bad, &|_| None).unwrap_err());
        let checks = run_static_checks(bad, &StaticCheckContext::new());
        clean(&checks);
        assert_eq!(checks.gaps.len(), 1);
    }
}

#[test]
fn ddl_and_partition_helpers_use_only_the_sql_body() {
    let mut catalog = catalog();
    assert!(catalog.add_function_sql(
        "config { type: 'operations' }\nCREATE TEMP FUNCTION twice(x INT64) AS (x + x)"
    ));
    assert_eq!(catalog.function_type("twice"), Some(&GType::Int64));
    assert_eq!(
        partition_pruning::declared_variables([
            "js { const s = 'DECLARE hidden INT64'; }\nDECLARE visible INT64;"
        ]),
        ["visible"]
    );
    assert!(
        partition_pruning::partitioning_from_expression("DATE(${column})", &|_| panic!()).is_none()
    );
}

#[test]
fn literal_and_computed_targets_are_distinct() {
    let result = infer_query("SELECT amount FROM `${ref('raw', 'events')}`", &catalog());
    assert_eq!(result.columns.unwrap()[0].ty, Some(GType::Int64));
    let dynamic = "SELECT ${private_js_marker()} FROM ${ref(dynamicName)}";
    let result = infer_query(dynamic, &catalog());
    clean(&result);
    assert!(result.findings.is_empty(), "{result:?}");
    assert_eq!(result.columns.unwrap()[0].name, None);
    let pruning = partition_pruning::check_sql(dynamic, &|_| panic!("no known table")).unwrap();
    assert!(pruning.0.is_empty());
    let partial =
        "SELECT field_${a}_${b}_name, amount FROM ${ref('raw', 'events')} e CROSS JOIN prior p";
    let result = infer_query(partial, &catalog());
    assert!(result.findings.is_empty(), "{result:?}");
    let qualified = qualify_sql(partial, &catalog()).unwrap();
    assert_eq!(qualified.sql, partial.replace(", amount", ", e.amount"));
}

#[test]
fn plain_sql_literals_and_comments_do_not_enable_sqlx() {
    let sql = "SELECT '${' AS value /*\nconfig {\n*/";
    assert_eq!(
        infer_query(sql, &catalog()).columns.unwrap()[0].ty,
        Some(GType::String)
    );
    assert_eq!(qualify_sql(sql, &catalog()).unwrap().sql, sql);
}

#[test]
fn a_parenthesized_filter_on_another_column_is_still_reported() {
    let (issues, _) = partition_pruning::check_sql(
        "SELECT id FROM raw.events WHERE (region = 'eu') AND id > 0",
        &|_| Some(Partitioning::new("event_day", Some("DATE"))),
    )
    .unwrap();
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0].rule, "other_column");
}
