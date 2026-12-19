//! A staged job-lineage table compared with the repository's lineage (`kumosql_pipeline::job_reads`).

use kumosql_pipeline::job_reads::{
    compare_job_reads, parse_job_reads, read_job_reads, CompareOptions, JobReadMapping,
};
use kumosql_pipeline::{HistoryWindow, Pipeline};

fn repository() -> Pipeline {
    Pipeline::from_sql([
        (
            "stg.orders",
            "SELECT order_id, customer_id, amount, note FROM raw.orders",
        ),
        (
            "mart.revenue",
            "SELECT customer_id, SUM(amount) AS revenue FROM stg.orders GROUP BY customer_id",
        ),
        (
            "mart.lookup",
            "SELECT c.customer_id, c.region FROM raw.customers c",
        ),
    ])
}

const CSV: &str =
    "job_id,referenced_table,referenced_column,user_email,creation_time,destination_table\n\
j1,raw.orders,order_id,ann@example.test,2026-11-02T01:00:00Z,stg.orders\n\
j1,raw.orders,amount,ann@example.test,2026-11-02T01:00:00Z,stg.orders\n\
j2,stg.orders,customer_id,bob@example.test,2026-11-03T01:00:00Z,mart.revenue\n\
j2,stg.orders,amount,bob@example.test,2026-11-03T01:00:00Z,mart.revenue\n\
j3,stg.orders,discount,bob@example.test,2026-11-04T01:00:00Z,\n\
j4,mart.revenue,revenue,cy@example.test,2026-11-04T02:00:00Z,\n\
j5,scratch.adhoc,x,cy@example.test,2026-11-05T02:00:00Z,\n\
j6,raw.orders,order_id,ann@example.test,2026-12-20T01:00:00Z,stg.orders\n\
j7,`proj`.`_abc123`.`anon`,c,ann@example.test,2026-11-05T02:00:00Z,\n\
j8,region.INFORMATION_SCHEMA.JOBS,c,ann@example.test,2026-11-05T02:00:00Z,\n";

fn reads() -> kumosql_pipeline::job_reads::JobReads {
    parse_job_reads(CSV, "export.csv", true, &JobReadMapping::default()).unwrap()
}

#[test]
fn reads_the_repository_does_not_explain_are_found_with_counts_and_examples() {
    let cmp = compare_job_reads(&repository(), &reads(), &CompareOptions::default());
    assert_eq!(cmp.input.rows, 8);
    assert_eq!(cmp.input.skipped["anonymous_table"], 1);
    assert_eq!(cmp.input.skipped["system_table"], 1);
    assert_eq!(cmp.input.distinct_users, Some(3));
    let tables = &cmp.unexplained_reads.tables;
    // scratch.adhoc is unknown; mart.revenue is a model no model reads
    assert_eq!(tables.count, 2);
    assert_eq!(tables.by_kind["unknown_to_repository"], 1);
    assert_eq!(tables.by_kind["not_read_by_repository"], 1);
    let names: Vec<&str> = tables.examples.iter().map(|t| t.table.as_str()).collect();
    assert_eq!(names, ["mart.revenue", "scratch.adhoc"]);
    // stg.orders.discount is read by a job but by no model
    let columns = &cmp.unexplained_reads.columns;
    assert!(cmp.unexplained_reads.columns_compared);
    assert_eq!(columns.count, 1);
    assert_eq!(columns.examples[0].table, "stg.orders");
    assert_eq!(columns.examples[0].column, "discount");
    assert_eq!(columns.examples[0].kind, "column_not_read_by_repository");
}

#[test]
fn repository_edges_no_job_exercised_are_found_inside_the_window() {
    let options = CompareOptions {
        window: HistoryWindow::new("2026-11-01", "2026-12-01"),
        examples: 10,
    };
    let cmp = compare_job_reads(&repository(), &reads(), &options);
    assert_eq!(cmp.input.rows_outside_window, 1);
    let tables = &cmp.unexercised_edges.tables;
    assert_eq!(cmp.unexercised_edges.matching, "by_destination");
    // raw.customers -> mart.lookup was never read; raw.orders -> stg.orders and stg.orders ->
    // mart.revenue were
    assert_eq!(tables.total, 3);
    assert_eq!(tables.exercised, 2);
    assert_eq!(tables.unexercised, 1);
    assert_eq!(tables.examples[0].source, "raw.customers");
    assert_eq!(tables.examples[0].model, "mart.lookup");
    let columns = &cmp.unexercised_edges.columns;
    assert!(columns.unexercised > 0);
    assert!(columns
        .examples
        .iter()
        .any(|e| e.source_table == "raw.customers" && e.source_column == "region"));
    // raw.orders.order_id was read (j1) and feeds stg.orders
    assert!(!columns
        .examples
        .iter()
        .any(|e| e.source_table == "raw.orders" && e.source_column == "order_id"));
}

#[test]
fn a_window_that_holds_no_job_leaves_every_edge_unexercised() {
    let options = CompareOptions {
        window: HistoryWindow::new("2025-01-01", "2025-02-01"),
        examples: 2,
    };
    let cmp = compare_job_reads(&repository(), &reads(), &options);
    assert_eq!(cmp.input.rows_in_window, 0);
    assert_eq!(cmp.unexercised_edges.tables.exercised, 0);
    assert_eq!(cmp.unexercised_edges.tables.unexercised, 3);
    assert_eq!(cmp.unexercised_edges.tables.examples.len(), 2);
    assert_eq!(cmp.unexplained_reads.tables.count, 0);
}

#[test]
fn without_a_destination_an_edge_counts_when_its_source_was_read() {
    let csv = "job_id,referenced_table\nj1,raw.orders\nj2,stg.orders\n";
    let reads = parse_job_reads(csv, "export.csv", true, &JobReadMapping::default()).unwrap();
    let cmp = compare_job_reads(&repository(), &reads, &CompareOptions::default());
    assert_eq!(cmp.unexercised_edges.matching, "by_source");
    assert_eq!(cmp.unexercised_edges.tables.unexercised, 1);
    assert!(!cmp.unexercised_edges.columns_compared);
    assert_eq!(cmp.unexercised_edges.columns.total, 0);
    assert!(!cmp.unexplained_reads.columns_compared);
    assert_eq!(cmp.input.distinct_users, None);
}

#[test]
fn the_destination_must_match_when_the_export_names_one() {
    let csv = "job_id,referenced_table,destination_table\nj1,stg.orders,mart.lookup\n";
    let reads = parse_job_reads(csv, "export.csv", true, &JobReadMapping::default()).unwrap();
    let cmp = compare_job_reads(&repository(), &reads, &CompareOptions::default());
    // stg.orders was read, but to build another table than mart.revenue
    let edges = &cmp.unexercised_edges.tables.examples;
    assert!(edges
        .iter()
        .any(|e| e.source == "stg.orders" && e.model == "mart.revenue"));
}

#[test]
fn json_lines_with_nested_references_and_a_custom_mapping_are_read() {
    let jsonl = [
        r#"{"id":"a1","ref":{"project_id":"acme","dataset_id":"raw","table_id":"orders"},"cols":["order_id","amount"],"ts":"2026-11-02 01:00:00 UTC","who":"u1"}"#,
        r#"{"id":"a2","ref":"stg.orders","cols":["customer_id"],"ts":1793581200,"who":"u2"}"#,
    ]
    .join("\n");
    let mapping = JobReadMapping::from_pairs([
        "job_id=id",
        "table=ref",
        "column=cols",
        "user=who",
        "time=ts",
    ])
    .unwrap();
    let reads = parse_job_reads(&jsonl, "x.jsonl", false, &mapping).unwrap();
    assert_eq!(reads.len(), 3);
    assert_eq!(reads.formats, ["jsonl"]);
    assert_eq!(reads.mapping.table, "ref");
    let cmp = compare_job_reads(&repository(), &reads, &CompareOptions::default());
    assert_eq!(cmp.input.jobs, 2);
    assert_eq!(cmp.input.distinct_users, Some(2));
    // acme.raw.orders names the repository's raw.orders through the default project
    assert_eq!(cmp.unexplained_reads.tables.count, 0);
}

#[test]
fn a_missing_mapped_column_is_an_error_that_names_columns_not_values() {
    let csv = "job_id,referenced_table\nj1,secret_value_tbl\n";
    let mapping = JobReadMapping::from_pairs(["user=who"]).unwrap();
    let err = parse_job_reads(csv, "export.csv", true, &mapping).unwrap_err();
    assert!(err.0.contains("who"), "{err}");
    assert!(!err.0.contains("secret_value_tbl"));
    let err = parse_job_reads(
        "job_id,b\n1,2\n",
        "export.csv",
        true,
        &JobReadMapping::default(),
    )
    .unwrap_err();
    assert!(err.0.contains("referenced_table"));
    assert!(JobReadMapping::from_pairs(["nope=x"]).is_err());
    assert!(JobReadMapping::from_pairs(["table=a", "table=b"]).is_err());
    assert!(JobReadMapping::from_pairs(["table"]).is_err());
}

#[test]
fn user_names_never_appear_in_output_or_debug_text() {
    let reads = reads();
    let cmp = compare_job_reads(&repository(), &reads, &CompareOptions::default());
    let json = serde_json::to_string(&cmp).unwrap();
    let debug = format!("{reads:?}{cmp:?}");
    for user in ["ann@example.test", "bob@example.test", "cy@example.test"] {
        assert!(!json.contains(user));
        assert!(!debug.contains(user));
    }
}

#[test]
fn the_output_is_deterministic_and_holds_no_clock_time() {
    let a = serde_json::to_string(&compare_job_reads(
        &repository(),
        &reads(),
        &CompareOptions::default(),
    ))
    .unwrap();
    let b = serde_json::to_string(&compare_job_reads(
        &repository(),
        &reads(),
        &CompareOptions::default(),
    ))
    .unwrap();
    assert_eq!(a, b);
}

#[test]
fn rows_with_no_time_are_counted_when_the_window_has_a_bound() {
    let csv = "job_id,referenced_table,creation_time\nj1,raw.orders,\nj2,raw.orders,2026-11-02T00:00:00Z\n";
    let reads = parse_job_reads(csv, "e.csv", true, &JobReadMapping::default()).unwrap();
    let options = CompareOptions {
        window: HistoryWindow::new("2026-11-01", "2026-12-01"),
        examples: 5,
    };
    let cmp = compare_job_reads(&repository(), &reads, &options);
    assert_eq!(cmp.input.rows_without_time, 1);
    assert_eq!(cmp.input.rows_in_window, 1);
}

#[test]
fn an_incompletely_read_reader_makes_column_findings_unverifiable() {
    let pipeline = Pipeline::from_sql([("mart.wide", "SELECT * FROM raw.events")]);
    let csv = "job_id,referenced_table,referenced_column\nj1,raw.events,kind\n";
    let reads = parse_job_reads(csv, "e.csv", true, &JobReadMapping::default()).unwrap();
    let cmp = compare_job_reads(&pipeline, &reads, &CompareOptions::default());
    assert_eq!(cmp.unexplained_reads.columns.count, 0);
    assert_eq!(cmp.unexplained_reads.columns_unverifiable, 1);
}

#[test]
fn parquet_and_unreadable_files_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let parquet = dir.path().join("lineage.parquet");
    std::fs::write(&parquet, b"PAR1").unwrap();
    let err = read_job_reads(&[parquet], &JobReadMapping::default()).unwrap_err();
    assert!(err.0.contains("Parquet"));
    let missing = dir.path().join("none.csv");
    assert!(read_job_reads(&[missing], &JobReadMapping::default()).is_err());
    let csv = dir.path().join("a.csv");
    std::fs::write(&csv, CSV).unwrap();
    let reads = read_job_reads(&[csv], &JobReadMapping::default()).unwrap();
    assert_eq!(reads.sources, ["a.csv"]);
    assert_eq!(reads.formats, ["csv"]);
}

#[test]
fn the_example_limit_bounds_every_list() {
    let options = CompareOptions {
        window: HistoryWindow::unbounded(),
        examples: 1,
    };
    let cmp = compare_job_reads(&repository(), &reads(), &options);
    assert_eq!(cmp.unexplained_reads.tables.count, 2);
    assert_eq!(cmp.unexplained_reads.tables.examples.len(), 1);
    assert!(cmp.unexercised_edges.columns.examples.len() <= 1);
}
