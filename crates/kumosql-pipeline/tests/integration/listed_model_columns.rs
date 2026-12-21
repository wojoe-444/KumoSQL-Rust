//! `SELECT *` with a `--schema` snapshot: a star over listed columns expands, and a model whose own
//! query cannot be expanded but whose columns are listed is where lineage ends.

use std::collections::BTreeMap;

use kumosql_pipeline::table_profile::{
    profile_model, profile_pipeline, DeclaredGrains, MetricResolver, Resolved,
};
use kumosql_pipeline::{load_from_files, ColumnRef, Pipeline, SchemaFile, SourceEnd};

const ORDERS: [&str; 3] = ["order_id", "customer_id", "amount"];

fn schema(tables: &[(&str, &[&str])]) -> SchemaFile {
    let tables: BTreeMap<&str, serde_json::Value> = tables
        .iter()
        .map(|(table, columns)| {
            let fields: Vec<_> = columns
                .iter()
                .map(|name| serde_json::json!({"name": name, "type": "NUMERIC"}))
                .collect();
            (*table, serde_json::json!({ "fields": fields }))
        })
        .collect();
    SchemaFile::parse(&serde_json::to_string(&tables).unwrap(), "schema").unwrap()
}

/// A project with default project `p` and dataset `mart`.
fn project(models: &[(&str, &str)], schema: &SchemaFile) -> Pipeline {
    let mut files = BTreeMap::from([(
        "workflow_settings.yaml".to_string(),
        "defaultProject: p\ndefaultDataset: mart\n".to_string(),
    )]);
    for (name, sql) in models {
        files.insert(
            format!("definitions/{name}.sqlx"),
            format!("config {{ type: \"table\" }}\n{sql}\n"),
        );
    }
    load_from_files(&files, Some(schema.to_source_schema())).unwrap()
}

/// Each output column of a model with its meaning, or `?` and the reason it is unknown.
fn meanings(pipeline: &Pipeline, model: &str) -> Vec<(String, String)> {
    let profile = profile_model(pipeline, &format!("p.mart.{model}"), &DeclaredGrains::new())
        .unwrap_or_else(|| panic!("no model {model}"));
    profile
        .attributes
        .into_iter()
        .map(|a| {
            let text = a
                .meaning
                .unwrap_or_else(|| format!("?{}", a.reason.unwrap_or_default()));
            (a.column.to_lowercase(), text)
        })
        .collect()
}

fn meaning(pipeline: &Pipeline, model: &str, column: &str) -> String {
    meanings(pipeline, model)
        .into_iter()
        .find(|(c, _)| c == column)
        .unwrap_or_else(|| panic!("{model} has no column {column}"))
        .1
}

const REPORT: &str =
    "SELECT SUM(amount) AS total, COUNT(DISTINCT customer_id) AS customers FROM ${ref(\"stg\")}";

fn assert_report_reads(pipeline: &Pipeline, table: &str, shape: &str) {
    assert_eq!(
        meaning(pipeline, "report", "total"),
        format!("agg:SUM(col:{table}.amount)"),
        "{shape}"
    );
    assert_eq!(
        meaning(pipeline, "report", "customers"),
        format!("agg:COUNT(DISTINCT col:{table}.customer_id)"),
        "{shape}"
    );
}

#[test]
fn a_star_over_a_listed_table_expands_however_the_project_is_spelled() {
    for (written, listed) in [
        ("`p.raw.orders`", "p.raw.orders"),
        ("raw.orders", "raw.orders"),
        ("raw.orders", "p.raw.orders"),
        ("`p.raw.orders`", "raw.orders"),
    ] {
        let sql = format!("SELECT * FROM {written}");
        let pipeline = project(
            &[("stg", &sql), ("report", REPORT)],
            &schema(&[(listed, &ORDERS)]),
        );
        assert_report_reads(&pipeline, "p.raw.orders", &format!("{written} / {listed}"));
    }
}

#[test]
fn another_projects_table_is_not_taken_for_the_listed_one() {
    let pipeline = project(
        &[
            ("stg", "SELECT * FROM `other.raw.orders`"),
            ("report", REPORT),
        ],
        &schema(&[("p.raw.orders", &ORDERS)]),
    );
    assert_eq!(meaning(&pipeline, "report", "total"), "?unexpanded_star");
}

#[test]
fn stars_through_ctes_chains_joins_and_unions_reach_the_base_table() {
    let tables = schema(&[
        ("p.raw.orders", &ORDERS),
        ("p.raw.customers", &["customer_id", "region"]),
    ]);
    for stg in [
        "WITH base AS (SELECT * FROM raw.orders) SELECT * FROM base",
        "SELECT o.*, o.amount * 2 AS doubled FROM raw.orders AS o",
        "SELECT * EXCEPT (order_id) FROM raw.orders",
        "SELECT * FROM raw.orders JOIN raw.customers USING (customer_id)",
        "SELECT * FROM raw.orders UNION ALL SELECT * FROM raw.orders",
        "WITH a AS (SELECT * FROM raw.orders), b AS (SELECT * FROM raw.customers) \
         SELECT customer_id, amount, region FROM a JOIN b USING (customer_id)",
    ] {
        let pipeline = project(&[("stg", stg), ("report", REPORT)], &tables);
        assert_report_reads(&pipeline, "p.raw.orders", stg);
    }
    let chain = project(
        &[
            ("first", "SELECT * FROM raw.orders"),
            ("second", "SELECT * FROM ${ref(\"first\")}"),
            ("stg", "SELECT * FROM ${ref(\"second\")}"),
            ("report", REPORT),
        ],
        &tables,
    );
    assert_report_reads(&chain, "p.raw.orders", "chain");
}

#[test]
fn a_model_that_cannot_be_expanded_ends_at_its_listed_columns() {
    let tables = schema(&[("p.mart.stg", &ORDERS)]);
    for stg in [
        "SELECT * FROM raw.nowhere",
        "SELECT * FROM ${dynamicTable()}",
        "SELECT * FROM WHERE ((",
        "WITH x AS (SELECT * FROM raw.nowhere) SELECT * FROM x",
        "SELECT * FROM (SELECT * FROM raw.nowhere)",
        "SELECT * FROM raw.nowhere UNION ALL SELECT * FROM raw.elsewhere",
    ] {
        let pipeline = project(&[("stg", stg), ("report", REPORT)], &tables);
        assert_report_reads(&pipeline, "p.mart.stg", stg);
        assert_eq!(
            meanings(&pipeline, "stg"),
            ORDERS
                .iter()
                .map(|c| (c.to_string(), format!("col:p.mart.stg.{c}")))
                .collect::<Vec<_>>(),
            "{stg}"
        );
        let trace = pipeline.trace_column(&ColumnRef::new("p.mart.report", "total"));
        assert_eq!(
            trace.sources.into_iter().collect::<Vec<_>>(),
            [ColumnRef::new("p.mart.stg", "amount")],
            "{stg}"
        );
        assert!(trace.unknown.is_empty(), "{stg}: {:?}", trace.unknown);
    }
}

#[test]
fn the_end_of_a_listed_model_counts_as_declared() {
    let pipeline = project(
        &[("stg", "SELECT * FROM raw.nowhere"), ("report", REPORT)],
        &schema(&[("mart.stg", &ORDERS)]),
    );
    let trace = pipeline.trace_column_with(
        &ColumnRef::new("p.mart.report", "total"),
        &Default::default(),
    );
    assert_eq!(
        trace.ends,
        [(ColumnRef::new("p.mart.stg", "amount"), SourceEnd::Declared)]
    );
}

#[test]
fn a_computed_column_keeps_its_formula() {
    let tables = schema(&[("p.mart.stg", &ORDERS)]);
    let pipeline = project(
        &[("stg", "SELECT *, amount * 2 AS doubled FROM raw.nowhere")],
        &tables,
    );
    assert_eq!(
        meaning(&pipeline, "stg", "doubled"),
        "expr:col:raw.nowhere.amount * 2"
    );
    assert_eq!(meaning(&pipeline, "stg", "amount"), "col:p.mart.stg.amount");

    let replaced = project(
        &[(
            "stg",
            "SELECT * REPLACE (amount * 100 AS amount) FROM raw.nowhere",
        )],
        &tables,
    );
    assert_eq!(
        meaning(&replaced, "stg", "amount"),
        "expr:col:raw.nowhere.amount * 100"
    );
    assert_eq!(
        meaning(&replaced, "stg", "order_id"),
        "col:p.mart.stg.order_id"
    );
}

#[test]
fn a_column_the_schema_does_not_list_stays_unknown() {
    let pipeline = project(
        &[
            ("stg", "SELECT * EXCEPT (order_id) FROM raw.nowhere"),
            (
                "report",
                "SELECT SUM(missing) AS a, SUM(order_id) AS b FROM ${ref(\"stg\")}",
            ),
        ],
        &schema(&[("p.mart.stg", &ORDERS)]),
    );
    // neither a column the schema lacks nor one the query drops
    for column in ["a", "b"] {
        let found = meaning(&pipeline, "report", column);
        assert!(found.starts_with('?'), "{column}: {found}");
    }
    assert_eq!(
        pipeline.untraced_reason(&ColumnRef::new("p.mart.stg", "missing")),
        Some("unknown_column".to_string())
    );

    // without a schema nothing changes
    let unlisted = project(
        &[("stg", "SELECT * FROM raw.nowhere"), ("report", REPORT)],
        &SchemaFile::default(),
    );
    assert_eq!(meaning(&unlisted, "report", "total"), "?unexpanded_star");
}

#[test]
fn metric_resolution_ends_at_the_listed_model() {
    let pipeline = project(
        &[("stg", "SELECT * FROM raw.nowhere"), ("report", REPORT)],
        &schema(&[("p.mart.stg", &ORDERS)]),
    );
    let mut resolver = MetricResolver::new(&pipeline, &DeclaredGrains::new());
    let Resolved::Source { meaning } = resolver.output("p.mart.stg", "amount") else {
        panic!("amount of stg is not a source column");
    };
    assert_eq!(meaning, "col:p.mart.stg.amount");
    assert_eq!(resolver.column_type(&meaning), Some("NUMERIC".to_string()));
}

#[test]
fn named_queries_end_at_a_listed_model_too() {
    let tables = schema(&[("mart.stg", &ORDERS)]);
    let pipeline = Pipeline::from_queries(
        [
            ("mart.stg", "SELECT * FROM raw.nowhere"),
            ("mart.report", "SELECT SUM(amount) AS total FROM mart.stg"),
        ],
        Some(tables.to_source_schema()),
    );
    let profiles = profile_pipeline(&pipeline, &DeclaredGrains::new());
    assert_eq!(
        profiles["mart.report"]
            .attribute("total")
            .and_then(|a| a.meaning.as_deref()),
        Some("agg:SUM(col:mart.stg.amount)")
    );
}
