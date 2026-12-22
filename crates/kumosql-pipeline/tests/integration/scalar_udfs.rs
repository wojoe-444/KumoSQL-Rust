//! Scalar SQL UDFs in pipeline and job lineage: calls traced through their bodies, caller-supplied
//! definitions, per-script temporary functions, and the calls left as written.

use std::collections::{BTreeMap, HashMap};

use kumosql_pipeline::job_sql::{script_steps, with_jobs, JobScript, JobSet};
use kumosql_pipeline::lineage::Catalog;
use kumosql_pipeline::*;
use kumosql_sql::ast::TableName;

const NORMALIZE: &str = "CREATE TEMP FUNCTION norm_state(s STRING) AS (\n  CASE UPPER(TRIM(s)) WHEN 'CALIF' THEN 'CA' WHEN 'CALIFORNIA' THEN 'CA' ELSE UPPER(TRIM(s)) END\n);\n";

fn sources(p: &Pipeline, table: &str, column: &str) -> Vec<String> {
    p.trace_column(&ColumnRef::new(table, column))
        .sources
        .iter()
        .map(|s| s.to_string())
        .collect()
}

fn hop_expression(p: &Pipeline, table: &str, column: &str) -> String {
    p.trace_column(&ColumnRef::new(table, column)).hops[0]
        .expression
        .clone()
        .unwrap_or_default()
}

fn udf_gaps(p: &Pipeline, model: &str) -> Vec<String> {
    messages(p, model, "udf_not_modeled")
}

fn messages(p: &Pipeline, model: &str, code: &str) -> Vec<String> {
    p.all_diagnostics()
        .into_iter()
        .filter(|d| d.model == model && d.code == code)
        .map(|d| d.message)
        .collect()
}

#[test]
fn a_temporary_function_is_traced_through_its_case_body() {
    let sql = format!(
        "{NORMALIZE}CREATE OR REPLACE TABLE d.addresses AS\nSELECT id, norm_state(a.state) AS state FROM raw.addresses AS a"
    );
    let p = Pipeline::from_sql(sql.as_str());
    assert_eq!(sources(&p, "d.addresses", "state"), ["raw.addresses.state"]);
    let expression = hop_expression(&p, "d.addresses", "state");
    assert!(
        expression.starts_with("CASE UPPER(TRIM(state)) WHEN 'CALIF' THEN 'CA'"),
        "{expression}"
    );
    let trace = p.trace_column(&ColumnRef::new("d.addresses", "state"));
    assert_eq!(trace.hops[0].transform, Transform::Computed);
    assert!(trace.complete(), "{:?}", trace.unknown);

    // The query as written is unchanged for tools that compare or edit SQL.
    let written = kumosql_sql::query_to_sql(p.model_query("d.addresses").unwrap());
    assert!(written.contains("norm_state(a.state)"), "{written}");
    let modeled = p.modeled_functions("d.addresses").unwrap();
    assert_eq!(modeled.modeled.get("norm_state"), Some(&1));
    assert!(modeled.gaps.is_empty());
    assert!(udf_gaps(&p, "d.addresses").is_empty());
}

#[test]
fn an_argument_the_body_ignores_is_not_a_source() {
    let p = Pipeline::from_sql([(
        "d.picked",
        "CREATE TEMP FUNCTION first_of(a ANY TYPE, b ANY TYPE) AS (a);\n\
         SELECT first_of(x, y) AS x, first_of(STRUCT(x AS k), y).k AS k2 FROM raw.t",
    )]);
    assert_eq!(sources(&p, "d.picked", "x"), ["raw.t.x"]);
    assert_eq!(
        p.trace_column(&ColumnRef::new("d.picked", "x")).hops[0].transform,
        Transform::Passthrough
    );
    assert_eq!(sources(&p, "d.picked", "k2"), ["raw.t.x"]);
}

#[test]
fn nested_functions_and_struct_fields_resolve() {
    let p = Pipeline::from_sql([(
        "d.out",
        "CREATE TEMP FUNCTION clean(s STRING) AS (LOWER(TRIM(s)));\n\
         CREATE TEMP FUNCTION city_key(addr ANY TYPE) AS (CONCAT(clean(addr.city), '|', clean(addr.zip)));\n\
         SELECT city_key(o.shipping) AS k FROM raw.orders AS o",
    )]);
    assert_eq!(
        hop_expression(&p, "d.out", "k"),
        "CONCAT(LOWER(TRIM(o.shipping.city)), '|', LOWER(TRIM(o.shipping.zip)))"
    );
    let modeled = &p.modeled_functions("d.out").unwrap().modeled;
    assert_eq!(modeled["city_key"], 1);
    assert_eq!(modeled["clean"], 2);
}

#[test]
fn caller_supplied_persistent_definitions_resolve_by_dataset_or_full_name() {
    let p = Pipeline::from_sql([
        (
            "mart.people",
            "SELECT id, util.clean(name) AS name FROM raw.people",
        ),
        (
            "mart.vendors",
            "SELECT `acme.util.clean`(vendor_name) AS vendor FROM raw.vendors",
        ),
    ])
    .with_function_definitions(
        "CREATE OR REPLACE FUNCTION `acme.util.clean`(s STRING) AS (LOWER(TRIM(s)))",
    );
    assert_eq!(
        hop_expression(&p, "mart.people", "name"),
        "LOWER(TRIM(name))"
    );
    assert_eq!(sources(&p, "mart.people", "name"), ["raw.people.name"]);
    assert_eq!(
        hop_expression(&p, "mart.vendors", "vendor"),
        "LOWER(TRIM(vendor_name))"
    );
    // A one-part call never resolves to a persistent function.
    let q = Pipeline::from_sql([("m", "SELECT clean(name) AS n FROM raw.people")])
        .with_function_definitions("CREATE FUNCTION acme.util.clean(s STRING) AS (LOWER(s))");
    assert_eq!(hop_expression(&q, "m", "n"), "clean(name)");
    assert!(q.modeled_functions("m").is_none());
}

#[test]
fn a_persistent_function_defined_in_the_project_is_visible_to_every_model() {
    let files: BTreeMap<String, String> = [
        ("workflow_settings.yaml", "defaultProject: p\ndefaultDataset: d\n"),
        (
            "definitions/udfs.sqlx",
            "config { type: \"operations\" }\nCREATE OR REPLACE FUNCTION d.cents(x NUMERIC) AS (CAST(ROUND(x * 100) AS INT64))",
        ),
        (
            "definitions/orders.sqlx",
            "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }",
        ),
        (
            "definitions/order_cents.sqlx",
            "config { type: \"table\" }\nSELECT id, d.cents(amount) AS amount_cents FROM ${ref(\"orders\")}",
        ),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let p = load_from_files(&files, None).unwrap();
    let key = p.resolve("order_cents").unwrap();
    assert_eq!(
        hop_expression(&p, &key, "amount_cents"),
        "CAST(ROUND(CAST(amount AS NUMERIC) * 100) AS INT64)"
    );
    assert_eq!(sources(&p, &key, "amount_cents"), ["p.raw.orders.amount"]);
}

#[test]
fn temporary_functions_stay_in_the_script_that_defines_them() {
    let p = Pipeline::from_sql([
        (
            "d.a",
            "CREATE TEMP FUNCTION f(x INT64) AS (x + 1);\nSELECT f(n) AS n FROM raw.t",
        ),
        ("d.b", "SELECT f(n) AS n FROM raw.t"),
    ]);
    assert_eq!(hop_expression(&p, "d.a", "n"), "n + 1");
    assert_eq!(hop_expression(&p, "d.b", "n"), "f(n)");
    assert!(p.modeled_functions("d.b").is_none());
}

#[test]
fn unsafe_calls_stay_as_written_with_their_argument_lineage() {
    let p = Pipeline::from_sql([(
        "d.gaps",
        "CREATE TEMP FUNCTION js_upper(s STRING) RETURNS STRING LANGUAGE js AS r'''return s.toUpperCase();''';\n\
         CREATE TEMP FUNCTION label_of(c STRING) AS ((SELECT label FROM ref.codes WHERE code = c));\n\
         CREATE TEMP FUNCTION sq(x FLOAT64) AS (x * x);\n\
         SELECT js_upper(name) AS a, label_of(code) AS b, sq(RAND() * v) AS c, sq(v) AS d FROM raw.t",
    )]);
    assert_eq!(hop_expression(&p, "d.gaps", "a"), "js_upper(name)");
    assert_eq!(sources(&p, "d.gaps", "a"), ["raw.t.name"]);
    assert_eq!(hop_expression(&p, "d.gaps", "b"), "label_of(code)");
    assert_eq!(sources(&p, "d.gaps", "b"), ["raw.t.code"]);
    assert_eq!(sources(&p, "d.gaps", "c"), ["raw.t.v"]);
    assert_eq!(
        hop_expression(&p, "d.gaps", "d"),
        "CAST(v AS FLOAT64) * CAST(v AS FLOAT64)"
    );
    let mut gaps = udf_gaps(&p, "d.gaps");
    assert_eq!(gaps.len(), 2, "{gaps:?}");
    assert!(gaps
        .iter()
        .any(|m| m.contains("`js_upper`") && m.contains("(not_sql)")));
    let reads = messages(&p, "d.gaps", "udf_reads_tables");
    assert_eq!(reads.len(), 1, "{reads:?}");
    assert!(reads[0].contains("`label_of`"), "{reads:?}");
    gaps.extend(reads);
    assert!(gaps
        .iter()
        .any(|m| m.contains("`sq`") && m.contains("(repeated_argument)")));
    // Diagnostics name functions and reasons, never the function bodies.
    assert!(!gaps
        .iter()
        .any(|m| m.contains("toUpperCase") || m.contains("ref.codes")));
    // The body's table still counts as a read of the script.
    assert!(p.table_reads()["d.gaps"].contains("ref.codes"));
}

/// The unknown reasons of a column's trace.
fn unknown(p: &Pipeline, table: &str, column: &str) -> Vec<String> {
    let trace = p.trace_column(&ColumnRef::new(table, column));
    trace
        .unknown
        .into_iter()
        .map(|(_, reason)| reason)
        .collect()
}

#[test]
fn a_column_computed_by_a_table_reading_function_is_incomplete_downstream_too() {
    let p = Pipeline::from_sql([
        (
            "d.named",
            "WITH c AS (SELECT id, acme.util.label(code) AS l, util.total(items) AS n FROM raw.t)\n\
             SELECT id, CONCAT(l, '!') AS l, n FROM c",
        ),
        ("d.last", "SELECT id, l, n FROM d.named"),
    ])
    .with_function_definitions(
        "CREATE FUNCTION util.label(c STRING) AS (util.inner_label(TRIM(c)));\n\
         CREATE FUNCTION util.inner_label(c STRING) AS ((SELECT label FROM ref.codes WHERE code = c));\n\
         CREATE FUNCTION util.total(xs ARRAY<INT64>) AS ((SELECT SUM(x) FROM UNNEST(xs) AS x));",
    );
    for table in ["d.named", "d.last"] {
        assert_eq!(unknown(&p, table, "l"), ["udf_reads_tables"], "{table}");
        assert!(unknown(&p, table, "id").is_empty(), "{table}");
        // a subquery over the function's own argument reads no table
        assert!(unknown(&p, table, "n").is_empty(), "{table}");
    }
    assert!(p.table_reads()["d.named"].contains("ref.codes"));
    let reads = messages(&p, "d.named", "udf_reads_tables");
    assert_eq!(reads.len(), 1, "{reads:?}");
    assert!(messages(&p, "d.last", "udf_reads_tables").is_empty());
}

#[test]
fn a_table_function_without_a_definition_is_a_gap_and_a_builtin_one_is_not() {
    let codes = |p: &Pipeline| -> Vec<String> {
        let found = p.all_diagnostics();
        let codes = found.into_iter().map(|d| d.code);
        codes.filter(|c| c.starts_with("table_function")).collect()
    };
    let own = Pipeline::from_sql([("d.m", "SELECT r.id FROM util.recent(3) AS r")]);
    assert!(codes(&own).contains(&"table_function_unread".to_string()));
    let given = own.with_function_definitions(
        "CREATE TABLE FUNCTION util.recent(n INT64) AS (SELECT id FROM raw.t WHERE age < n)",
    );
    assert!(codes(&given).is_empty(), "{:?}", codes(&given));
    assert_eq!(sources(&given, "d.m", "id"), ["raw.t.id"]);
    let builtin = Pipeline::from_sql([(
        "d.m",
        "SELECT p.id FROM ML.PREDICT(MODEL d.model, (SELECT id FROM raw.t)) AS p",
    )]);
    assert!(!codes(&builtin).contains(&"table_function_unread".to_string()));
}

#[test]
fn recursion_and_ambiguity_are_not_expanded() {
    let p = Pipeline::from_sql([(
        "d.r",
        "CREATE TEMP FUNCTION ping(x INT64) AS (pong(x));\n\
         CREATE TEMP FUNCTION pong(x INT64) AS (ping(x) + 1);\n\
         SELECT ping(n) AS n FROM raw.t",
    )]);
    assert_eq!(hop_expression(&p, "d.r", "n"), "ping(n)");
    assert!(udf_gaps(&p, "d.r")
        .iter()
        .any(|m| m.contains("(recursive)")));

    let q = Pipeline::from_sql([("d.m", "SELECT util.f(n) AS n FROM raw.t")])
        .with_function_definitions("CREATE FUNCTION a.util.f(x INT64) AS (x)")
        .with_function_definitions("CREATE FUNCTION b.util.f(x INT64) AS (x + 1)");
    assert_eq!(hop_expression(&q, "d.m", "n"), "util.f(n)");
    assert!(udf_gaps(&q, "d.m")
        .iter()
        .any(|m| m.contains("(ambiguous)")));
}

#[test]
fn job_steps_keep_the_functions_they_call() {
    let text = format!(
        "{NORMALIZE}CREATE TEMP FUNCTION unused_fn(x INT64) AS (x);\n\
         CREATE OR REPLACE TABLE stage.addresses AS SELECT id, norm_state(state) AS state FROM raw.addresses;\n\
         CREATE OR REPLACE TABLE stage.ids AS SELECT id FROM raw.addresses;\n"
    );
    let mut job = JobScript::new("nightly_addresses", text);
    job.project = "legacy".into();
    job.dataset = "stage".into();
    let (steps, problems) = script_steps(&job);
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(steps.len(), 2);
    assert!(steps[0].sql.contains("CREATE TEMP FUNCTION norm_state"));
    assert!(!steps[0].sql.contains("unused_fn"));
    assert!(!steps[1].sql.contains("norm_state"));
    // Lines are kept, so statement positions still match the script.
    assert_eq!(steps[0].sql.lines().count(), job.text.lines().count());

    let set = JobSet {
        scripts: vec![job],
        ..JobSet::default()
    };
    let p = with_jobs(&Pipeline::from_sql([("mart.x", "SELECT 1 AS one")]), &[set]);
    let key = p.resolve("legacy.stage.addresses").unwrap();
    let hop = &p.trace_column(&ColumnRef::new(&key, "state")).hops[0];
    assert_eq!(hop.job_id.as_deref(), Some("nightly_addresses"));
    assert!(
        hop.expression
            .as_deref()
            .is_some_and(|e| e.starts_with("CASE UPPER(TRIM(state))")),
        "{:?}",
        hop.expression
    );
    assert_eq!(sources(&p, &key, "state"), ["legacy.raw.addresses.state"]);
}

struct Columns(HashMap<String, Vec<String>>);

impl Catalog for Columns {
    fn resolve(&self, table: &TableName) -> Option<String> {
        Some(table.dotted())
    }
    fn columns(&self, key: &str) -> Option<Vec<String>> {
        self.0.get(key).cloned()
    }
}

#[test]
fn standalone_trace_models_the_scripts_functions() {
    let catalog = Columns(HashMap::from([(
        "raw.t".to_string(),
        vec!["a".to_string(), "b".to_string()],
    )]));
    let traced = trace_query_sql(
        "CREATE TEMP FUNCTION keep_first(x ANY TYPE, y ANY TYPE) AS (x);\nSELECT keep_first(a, b) AS v FROM raw.t",
        &catalog,
        None,
    )
    .unwrap();
    let sources: Vec<String> = traced.columns[0]
        .sources
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert_eq!(sources, ["raw.t.a"]);
}
