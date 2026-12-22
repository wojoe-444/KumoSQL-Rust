//! `report_map` against a synthetic project whose answer key was written by hand before the
//! matcher existed (`tests/fixtures/report_map/answer_key.yaml`), against a name-similarity
//! baseline, and on small cases that must never be called proven.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use kumosql_analysis::malloy_serving::{check_serving, RunStatus, ServingInput, ServingReport};
use kumosql_analysis::metrics::{split_words, stem};
use kumosql_analysis::report_map::{
    map_report, CandidateLabel, ColumnLabel, ColumnMap, ReportMap, ReportMapOptions,
};
use kumosql_pipeline::malloy_check::import_loader;
use kumosql_pipeline::malloy_model::{read_malloy_dir, read_malloy_files, MalloyModel};
use kumosql_pipeline::{load_from_files, load_sqlx_project, Pipeline, SchemaFile};
use serde::Deserialize;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/report_map")
}

#[derive(Debug, Deserialize)]
struct Key {
    report: String,
    branch: Option<usize>,
    column: String,
    expect: Option<String>,
    label: String,
    trap: Option<String>,
}

struct Project {
    pipeline: Pipeline,
    schema: SchemaFile,
    malloy: MalloyModel,
}

fn project() -> Project {
    let root = fixture();
    let schema = SchemaFile::load(root.join("schema.json")).expect("schema");
    let pipeline =
        load_sqlx_project(&root, Some(schema.to_source_schema())).expect("the fixture project");
    let malloy = read_malloy_dir(&root.join("malloy"));
    assert!(malloy.unknown.is_empty(), "{:?}", malloy.unknown);
    Project {
        pipeline,
        schema,
        malloy,
    }
}

fn map(project: &Project, report: &str) -> ReportMap {
    let options = ReportMapOptions {
        schema: Some(&project.schema),
        ..ReportMapOptions::default()
    };
    map_report(&project.pipeline, report, &project.malloy, &options).expect("the report maps")
}

fn column<'a>(mapped: &'a ReportMap, key: &Key) -> &'a ColumnMap {
    mapped
        .columns
        .iter()
        .find(|c| c.column == key.column && c.branch == key.branch)
        .unwrap_or_else(|| panic!("no column {} {:?}", key.column, key.branch))
}

fn words(name: &str) -> BTreeSet<String> {
    split_words(name).iter().map(|w| stem(w)).collect()
}

/// Every field a name match could rank: declared fields, physical columns and joined rows.
fn all_fields(project: &Project) -> Vec<String> {
    let mut out = BTreeSet::new();
    for source in &project.malloy.sources {
        let rows = |name: &str| -> Vec<String> {
            let record = project
                .malloy
                .sources
                .iter()
                .find(|s| s.name == name)
                .expect("a source");
            let mut names: Vec<String> = record.dimensions.iter().map(|d| d.name.clone()).collect();
            if let Some(fields) = record
                .table
                .as_deref()
                .and_then(|t| project.schema.fields(t))
            {
                names.extend(fields.iter().map(|f| f.name.clone()));
            }
            names
        };
        for name in rows(&source.name) {
            out.insert(format!("{}.{name}", source.name));
        }
        for measure in &source.measures {
            out.insert(format!("{}.{}", source.name, measure.name));
        }
        for join in &source.joins {
            for name in rows(&join.target) {
                out.insert(format!("{}.{}.{name}", source.name, join.alias));
            }
        }
    }
    out.into_iter().collect()
}

/// Ranks every field by the words its own name shares with the column's.
fn baseline(fields: &[String], column: &str) -> Vec<String> {
    let want = words(column);
    let score = |field: &String| {
        let have = words(field.rsplit('.').next().unwrap_or(field));
        let shared = want.intersection(&have).count() as f64;
        shared / want.union(&have).count().max(1) as f64
    };
    let mut ranked: Vec<(f64, &String)> = fields.iter().map(|f| (score(f), f)).collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    ranked.into_iter().take(3).map(|(_, f)| f.clone()).collect()
}

fn label_name(label: ColumnLabel) -> &'static str {
    match label {
        ColumnLabel::Proven => "proven",
        ColumnLabel::Likely => "likely",
        ColumnLabel::NoMeasureYet => "no_measure_yet",
    }
}

#[test]
fn the_matcher_meets_the_hand_written_key_and_beats_names_alone() {
    let project = project();
    let keys: Vec<Key> = serde_yaml::from_str(
        &std::fs::read_to_string(fixture().join("answer_key.yaml")).expect("key"),
    )
    .expect("the key parses");
    let fields = all_fields(&project);
    let mut reports: BTreeMap<String, ReportMap> = BTreeMap::new();

    let (mut expected, mut top1, mut top3, mut base1, mut base3) = (0, 0, 0, 0, 0);
    let mut labels = 0;
    let mut failures = Vec::new();
    for key in &keys {
        let mapped = reports
            .entry(key.report.clone())
            .or_insert_with(|| map(&project, &key.report));
        let got = column(mapped, key);
        let ranked: Vec<&str> = got.candidates.iter().map(|c| c.field.as_str()).collect();
        let row = format!(
            "{}.{}{}: {} {:?}",
            key.report,
            key.column,
            key.branch.map(|b| format!("[{b}]")).unwrap_or_default(),
            label_name(got.label),
            ranked
        );
        println!("{row}");
        if let Some(want) = &key.expect {
            expected += 1;
            let names = baseline(&fields, &key.column);
            top1 += usize::from(ranked.first() == Some(&want.as_str()));
            top3 += usize::from(ranked.contains(&want.as_str()));
            base1 += usize::from(names.first() == Some(want));
            base3 += usize::from(names.contains(want));
            if ranked.first() != Some(&want.as_str()) {
                failures.push(format!("top-1 is not {want}: {row}"));
            }
        } else {
            // a gap: nothing may claim the column
            assert_eq!(got.label, ColumnLabel::NoMeasureYet, "{row}");
            assert!(
                got.candidates
                    .iter()
                    .all(|c| c.label == CandidateLabel::NameOnly),
                "{row}"
            );
        }
        if label_name(got.label) == key.label {
            labels += 1;
        } else {
            failures.push(format!("label is not {}: {row}", key.label));
        }
        if key.label != "proven" {
            assert_ne!(got.label, ColumnLabel::Proven, "{row}");
            assert!(
                got.candidates
                    .iter()
                    .all(|c| c.label != CandidateLabel::Proven),
                "{row}"
            );
        }
        if let Some(trap) = &key.trap {
            assert_ne!(ranked.first(), Some(&trap.as_str()), "{row}");
        }
    }
    let share = |n: usize, of: usize| n as f64 / of as f64;
    println!("\n| | top-1 | top-3 |\n|---|---|---|");
    println!("| report_map | {top1}/{expected} | {top3}/{expected} |");
    println!("| names alone | {base1}/{expected} | {base3}/{expected} |");
    println!("labels right: {labels}/{}", keys.len());
    for f in &failures {
        println!("MISS {f}");
    }
    assert!(top1 > base1 && top3 > base3, "{failures:?}");
    assert!(share(top1, expected) >= 0.9, "{failures:?}");
    assert_eq!(labels, keys.len(), "{failures:?}");
}

/// The draft as `serve` reads it, with the model's files beside it.
fn serve(project: &Project, mapped: &ReportMap) -> ServingReport {
    let root = fixture().join("malloy");
    let load = import_loader(&root);
    let mut input = ServingInput::new(
        "draft.malloy",
        mapped.draft_malloy.clone(),
        mapped.report.clone(),
    );
    input.load_import = Some(&load);
    input.pipeline = Some(&project.pipeline);
    input.schema = Some(&project.schema);
    check_serving(&input)
}

#[test]
fn every_draft_compiles_and_covers_the_report() {
    let project = project();
    for report in [
        "daily_sales",
        "web_traffic",
        "cash_movements",
        "regional_orders",
    ] {
        let mapped = map(&project, report);
        println!("----- {report}\n{}", mapped.draft_malloy);
        let served = serve(&project, &mapped);
        assert!(!served.runs.is_empty(), "{report}: {:?}", served.unknown);
        for run in &served.runs {
            assert_eq!(
                run.status,
                RunStatus::Compiled,
                "{report}: {:?}\n{}",
                run.reason,
                mapped.draft_malloy
            );
        }
        assert_eq!(
            served.columns.missing_in_runs.as_deref(),
            Some(&[][..]),
            "{report}"
        );
    }
}

#[test]
fn suggestions_checks_and_formulas_are_stated() {
    let project = project();
    let mapped = map(&project, "daily_sales");
    let get = |name: &str| {
        mapped
            .columns
            .iter()
            .find(|c| c.column == name)
            .expect("a column")
    };
    let markdowns = get("markdowns");
    let suggested = markdowns.suggested_malloy.as_ref().expect("a suggestion");
    assert_eq!(
        suggested.text,
        "measure: markdowns is discount_amount.sum()"
    );
    assert_eq!(suggested.file, "orders.malloy");
    assert!(markdowns.check.is_some());

    let banked = get("banked");
    assert_eq!(banked.label, ColumnLabel::Likely);
    assert!(
        banked.candidates[0]
            .differences
            .iter()
            .any(|d| d.contains("status = 'paid'")),
        "{:?}",
        banked.candidates[0].differences
    );
    assert_eq!(
        banked.suggested_malloy.as_ref().expect("a suggestion").text,
        "measure: banked is net_amount.sum() { where: status = 'paid' }"
    );
    assert!(banked
        .check
        .as_deref()
        .is_some_and(|c| c.contains("SELECT")));

    let turnover = get("turnover");
    assert_eq!(turnover.label, ColumnLabel::Proven);
    assert!(turnover.candidates[0].differences.is_empty());
    assert!(turnover.candidates[0]
        .notes
        .iter()
        .any(|n| n.contains("sum gives 0")));
    assert!(turnover.formula.text.contains("SUM(orders.net_amount)"));
    assert!(turnover
        .formula
        .trace
        .iter()
        .any(|t| t.contains("stg_orders")));
    assert!(!mapped.draft_malloy.contains("order_state"));
    assert!(mapped
        .draft_malloy
        .contains("status != 'test' and status is not null"));
    assert_eq!(mapped.summary.no_measure_yet, 1);
    assert_eq!(mapped.unmapped.len(), 1);
}

// ------------------------------------------------------------------ never proven

const SCHEMA: &str = r#"{
  "p.raw.orders": {"fields": [
    {"name": "order_id", "type": "INT64"}, {"name": "customer_id", "type": "INT64"},
    {"name": "referrer_id", "type": "INT64"}, {"name": "status", "type": "STRING"},
    {"name": "amount", "type": "NUMERIC"}]},
  "p.raw.returns": {"fields": [{"name": "amount", "type": "NUMERIC"}]},
  "p.raw.customers": {"fields": [
    {"name": "customer_id", "type": "INT64"}, {"name": "region", "type": "STRING"}]}
}"#;

fn case(sql: &str, malloy: &str) -> ReportMap {
    let schema = SchemaFile::parse(SCHEMA, "schema.json").expect("schema");
    let files = BTreeMap::from([(
        "definitions/report.sqlx".to_string(),
        format!(
            "config {{ type: \"table\", database: \"p\", schema: \"m\", name: \"report\" }}\n{sql}"
        ),
    )]);
    let pipeline = load_from_files(&files, Some(schema.to_source_schema())).expect("project");
    let malloy = read_malloy_files(&[("model.malloy".to_string(), malloy.to_string())]);
    let options = ReportMapOptions {
        schema: Some(&schema),
        ..ReportMapOptions::default()
    };
    map_report(&pipeline, "report", &malloy, &options).expect("maps")
}

fn source(body: &str) -> String {
    format!(
        "source: orders is bigquery.table('p.raw.orders') extend {{\n  primary_key: order_id\n{body}\n}}\n"
    )
}

fn assert_not_proven(mapped: &ReportMap, column: &str, because: &str) -> ColumnMap {
    let got = mapped
        .columns
        .iter()
        .find(|c| c.column == column)
        .expect("a column")
        .clone();
    assert_ne!(got.label, ColumnLabel::Proven, "{because}: {got:#?}");
    assert!(
        got.candidates
            .iter()
            .all(|c| c.label != CandidateLabel::Proven),
        "{because}: {got:#?}"
    );
    assert!(got.check.is_some(), "{because}: {got:#?}");
    got
}

#[test]
fn the_same_name_over_another_table_is_never_proven() {
    let mapped = case(
        "SELECT SUM(amount) AS revenue FROM `p.raw.returns`",
        &source("  measure: revenue is amount.sum()"),
    );
    assert_not_proven(&mapped, "revenue", "another table");
}

#[test]
fn a_different_filter_is_likely_and_named() {
    let mapped = case(
        "SELECT COUNTIF(status = 'paid') AS paid FROM `p.raw.orders`",
        &source("  measure: paid is count() { where: status = 'open' }"),
    );
    let got = assert_not_proven(&mapped, "paid", "another filter");
    assert_eq!(got.label, ColumnLabel::Likely);
    let differences = got.candidates[0].differences.join(" ");
    assert!(
        differences.contains("'paid'") && differences.contains("'open'"),
        "{differences}"
    );
}

#[test]
fn a_source_filter_the_report_lacks_is_not_proven() {
    let mapped = case(
        "SELECT SUM(amount) AS revenue FROM `p.raw.orders`",
        &source("  where: status = 'paid'\n  measure: revenue is amount.sum()"),
    );
    let got = assert_not_proven(&mapped, "revenue", "source filter");
    assert_eq!(got.label, ColumnLabel::Likely);
}

#[test]
fn malloy_not_equal_keeps_nulls_and_sql_drops_them() {
    let mapped = case(
        "SELECT SUM(amount) AS revenue FROM `p.raw.orders` WHERE status != 'test'",
        &source("  where: status != 'test'\n  measure: revenue is amount.sum()"),
    );
    // The report's filter is the stricter one, so adding it in `where:` settles the rows.
    assert_eq!(mapped.columns[0].label, ColumnLabel::Proven, "{mapped:#?}");
    // Without the report's filter the source's is a difference.
    let mapped = case(
        "SELECT SUM(amount) AS revenue FROM `p.raw.orders` WHERE status != 'test' OR status IS NULL",
        &source("  measure: revenue is amount.sum() { where: status != 'test' }"),
    );
    assert_not_proven(&mapped, "revenue", "conditional versus where");
    let mapped = case(
        "SELECT SUM(IF(status != 'test', amount, NULL)) AS revenue FROM `p.raw.orders`",
        &source("  measure: revenue is amount.sum() { where: status != 'test' }"),
    );
    assert_not_proven(&mapped, "revenue", "NULL statuses");
}

#[test]
fn a_fan_out_join_is_not_proven() {
    let mapped = case(
        "SELECT SUM(o.amount) AS revenue FROM `p.raw.orders` AS o \
         LEFT JOIN `p.raw.returns` AS r ON o.amount = r.amount",
        &source("  measure: revenue is amount.sum()"),
    );
    let got = assert_not_proven(&mapped, "revenue", "fan-out");
    assert_eq!(got.label, ColumnLabel::Likely);
}

#[test]
fn another_join_key_is_not_the_malloy_join() {
    let model = "source: customers is bigquery.table('p.raw.customers') extend {\n  primary_key: customer_id\n}\n\
                 source: orders is bigquery.table('p.raw.orders') extend {\n  primary_key: order_id\n  \
                 join_one: buyer is customers with customer_id\n  measure: order_count is count()\n}\n";
    let mapped = case(
        "SELECT c.region AS area, COUNT(*) AS n FROM `p.raw.orders` AS o \
         LEFT JOIN `p.raw.customers` AS c ON o.referrer_id = c.customer_id GROUP BY area",
        model,
    );
    assert_not_proven(&mapped, "area", "referrer");
    assert_not_proven(&mapped, "n", "referrer");
    let mapped = case(
        "SELECT c.region AS area, COUNT(*) AS n FROM `p.raw.orders` AS o \
         LEFT JOIN `p.raw.customers` AS c ON o.customer_id = c.customer_id GROUP BY area",
        model,
    );
    assert_eq!(mapped.summary.proven, 2, "{mapped:#?}");
    let mapped = case(
        "SELECT c.region AS area, COUNT(*) AS n FROM `p.raw.orders` AS o \
         JOIN `p.raw.customers` AS c ON o.customer_id = c.customer_id GROUP BY area",
        model,
    );
    assert_not_proven(&mapped, "n", "inner join");
}

#[test]
fn a_column_from_the_optional_side_of_a_join_is_only_likely() {
    let model = source("  measure: revenue is amount.sum()");
    // The filter of the joined side is not part of the column's definition.
    let joined = "WITH paid AS (SELECT order_id, customer_id, amount FROM `p.raw.orders` \
                  WHERE status = 'paid') ";
    let mapped = case(
        &format!(
            "{joined}SELECT SUM(paid.amount) AS revenue FROM `p.raw.customers` AS c \
             LEFT JOIN paid ON c.customer_id = paid.customer_id"
        ),
        &model,
    );
    let got = assert_not_proven(&mapped, "revenue", "optional side");
    assert_eq!(got.label, ColumnLabel::Likely);
    assert!(
        got.candidates[0]
            .differences
            .iter()
            .any(|d| d.contains("joined side")),
        "{got:#?}"
    );
    assert!(got.check.expect("a check").contains("SELECT SUM(amount)"));
    // Joined to its own table the columns look like the driving side's.
    for sql in [
        format!(
            "{joined}SELECT SUM(paid.amount) AS revenue FROM `p.raw.orders` AS o \
             LEFT JOIN paid ON o.order_id = paid.order_id"
        ),
        "SELECT SUM(p.amount) AS revenue FROM `p.raw.orders` AS o \
         LEFT JOIN (SELECT * FROM `p.raw.orders` WHERE status = 'paid') AS p USING (order_id)"
            .to_string(),
    ] {
        assert_not_proven(&case(&sql, &model), "revenue", "self join");
    }
}

#[test]
fn join_conditions_unions_and_samples_are_not_proven() {
    let model = source("  measure: order_count is count()");
    for (why, sql) in [
        (
            "a union under the count",
            "SELECT COUNT(*) AS n FROM (SELECT amount FROM `p.raw.orders` \
             UNION ALL SELECT amount FROM `p.raw.returns`)",
        ),
        (
            "a sample",
            "SELECT COUNT(*) AS n FROM `p.raw.orders` TABLESAMPLE SYSTEM (10 PERCENT)",
        ),
        (
            "a condition in ON",
            "SELECT COUNT(*) AS n FROM `p.raw.orders` AS o \
             LEFT JOIN `p.raw.customers` AS c \
             ON o.customer_id = c.customer_id AND o.status = 'paid'",
        ),
        (
            "a right join",
            "SELECT COUNT(*) AS n FROM `p.raw.orders` AS o \
             RIGHT JOIN `p.raw.customers` AS c ON o.customer_id = c.customer_id",
        ),
        (
            "a limited input",
            "SELECT COUNT(*) AS n FROM (SELECT * FROM `p.raw.orders` LIMIT 10)",
        ),
    ] {
        assert_not_proven(&case(sql, &model), "n", why);
    }
}

#[test]
fn a_filtered_measure_keeps_the_filter_it_refines() {
    let model = source(
        "  measure:\n    paid is count() { where: status = 'paid' }\n    \
         paid_mine is paid { where: customer_id = 1 }\n    \
         average is amount.sum() / count()\n    paid_average is average { where: status = 'paid' }",
    );
    let mapped = case(
        "SELECT COUNTIF(customer_id = 1) AS n FROM `p.raw.orders`",
        &model,
    );
    assert_not_proven(&mapped, "n", "the inner filter");
    let mapped = case(
        "SELECT COUNTIF(status = 'paid' AND customer_id = 1) AS n FROM `p.raw.orders`",
        &model,
    );
    assert_eq!(mapped.columns[0].label, ColumnLabel::Proven, "{mapped:#?}");
    let sql = "SELECT SAFE_DIVIDE(SUM(amount), COUNT(*)) AS a FROM `p.raw.orders`";
    let mapped = case(sql, &model);
    let proven: Vec<&str> = mapped.columns[0]
        .candidates
        .iter()
        .filter(|c| c.label == CandidateLabel::Proven)
        .map(|c| c.field.as_str())
        .collect();
    assert_eq!(proven, ["orders.average"], "{mapped:#?}");
}

#[test]
fn nested_unions_are_not_proven() {
    let mapped = case(
        "SELECT amount FROM (SELECT amount FROM `p.raw.orders` UNION ALL \
         SELECT amount FROM `p.raw.orders`) UNION ALL SELECT amount FROM `p.raw.orders`",
        &source("  measure: n is count()"),
    );
    assert!(
        mapped
            .columns
            .iter()
            .all(|c| c.label != ColumnLabel::Proven),
        "{mapped:#?}"
    );
}

#[test]
fn an_unresolved_column_is_not_proven() {
    let mapped = case(
        "SELECT SUM(amount * my_rate(status)) AS revenue FROM `p.raw.orders`",
        &source("  measure: revenue is amount.sum()"),
    );
    assert_not_proven(&mapped, "revenue", "a UDF");
}

#[test]
fn rows_aggregated_before_the_report_counts_them_are_not_proven() {
    let mapped = case(
        "WITH d AS (SELECT customer_id, SUM(amount) AS a FROM `p.raw.orders` GROUP BY customer_id) \
         SELECT COUNT(*) AS n FROM d",
        &source("  measure: order_count is count()"),
    );
    assert_not_proven(&mapped, "n", "grouped input");
}

#[test]
fn malloy_count_of_a_column_is_distinct() {
    let model = source("  measure: statuses is count(status)");
    let mapped = case("SELECT COUNT(status) AS n FROM `p.raw.orders`", &model);
    assert_not_proven(&mapped, "n", "rows, not distinct values");
    assert_eq!(
        mapped.columns[0]
            .suggested_malloy
            .as_ref()
            .expect("a suggestion")
            .text,
        "measure: n is count() { where: status is not null }"
    );
    let mapped = case(
        "SELECT COUNT(DISTINCT status) AS n FROM `p.raw.orders`",
        &model,
    );
    assert_eq!(mapped.columns[0].label, ColumnLabel::Proven, "{mapped:#?}");
}

#[test]
fn counting_the_primary_key_is_only_likely_counting_rows() {
    let mapped = case(
        "SELECT COUNT(DISTINCT order_id) AS n FROM `p.raw.orders`",
        &source("  measure: order_count is count()"),
    );
    let got = assert_not_proven(&mapped, "n", "a declared key");
    assert_eq!(got.label, ColumnLabel::Likely);
    assert!(got.check.expect("a check").contains("HAVING COUNT(*) > 1"));
}

#[test]
fn unknown_models_and_zero_top_are_errors() {
    let project = project();
    let options = ReportMapOptions::default();
    assert!(map_report(&project.pipeline, "nothing", &project.malloy, &options).is_err());
    let none = ReportMapOptions { top: 0, ..options };
    assert!(map_report(&project.pipeline, "daily_sales", &project.malloy, &none).is_err());
}
