//! A warehouse schema snapshot (an `INFORMATION_SCHEMA.COLUMNS` export) supplied to lineage:
//! unresolved columns resolve, `SELECT *` expands, `INSERT` without a column list maps by
//! position, and a table the snapshot shows is gone is `source_table_missing`.

use std::collections::BTreeMap;

use kumosql_pipeline::job_sql::{parse_job_history_str, with_jobs};
use kumosql_pipeline::loader::{
    load_from_files_with, parse_information_schema_columns_str, read_information_schema_columns,
};
use kumosql_pipeline::*;

/// One finished job-history row (`INFORMATION_SCHEMA.JOBS` shape).
fn job(id: &str, statement_type: &str, query: &str, destination: Option<&str>) -> String {
    let mut row = serde_json::json!({
        "job_id": id,
        "creation_time": "2026-11-20T07:00:00Z",
        "project_id": "proj",
        "statement_type": statement_type,
        "query": query,
        "state": "DONE",
    });
    if let Some(table) = destination {
        let parts: Vec<&str> = table.split('.').collect();
        row["destination_table"] = serde_json::json!({
            "project_id": parts[0], "dataset_id": parts[1], "table_id": parts[2]
        });
    }
    row.to_string()
}

fn history(rows: &[String]) -> job_sql::JobSet {
    parse_job_history_str(&rows.join("\n"), "history.jsonl").unwrap()
}

/// `raw.orders`, `raw.customers` and `mart.order_totals` as `INFORMATION_SCHEMA.COLUMNS` rows.
const COLUMNS_CSV: &str = "\
table_catalog,table_schema,table_name,column_name,ordinal_position,is_nullable,data_type
proj,raw,orders,order_id,1,NO,INT64
proj,raw,orders,customer_id,2,YES,INT64
proj,raw,orders,amount,3,YES,NUMERIC
proj,raw,orders,status,4,YES,STRING
proj,raw,customers,customer_id,1,NO,INT64
proj,raw,customers,region,2,YES,STRING
proj,raw,customers,status,3,YES,STRING
proj,mart,order_totals,order_ref,1,NO,INT64
proj,mart,order_totals,total,2,YES,NUMERIC
";

fn snapshot() -> WarehouseSchema {
    parse_information_schema_columns_str(COLUMNS_CSV, "columns.csv")
        .unwrap()
        .with_captured_at("2026-12-01T06:00:00Z")
}

fn record<'p>(p: &'p Pipeline, table: &str, column: &str) -> &'p ColumnLineage {
    p.explain_lineage()
        .get(&ColumnRef::new(table, column))
        .unwrap_or_else(|| panic!("no record for {table}.{column}: {:?}", p.explain_lineage()))
}

fn codes(p: &Pipeline, model: &str) -> Vec<String> {
    p.all_diagnostics()
        .into_iter()
        .filter(|d| d.model == model)
        .map(|d| d.code)
        .collect()
}

#[test]
fn json_json_lines_and_csv_exports_read_the_same() {
    let rows: Vec<serde_json::Value> = COLUMNS_CSV
        .lines()
        .skip(1)
        .map(|line| {
            let f: Vec<&str> = line.split(',').collect();
            // BigQuery's JSON export writes integers as strings; accept both
            serde_json::json!({
                "table_catalog": f[0], "table_schema": f[1], "table_name": f[2],
                "column_name": f[3], "ordinal_position": f[4], "is_nullable": f[5],
                "data_type": f[6],
            })
        })
        .collect();
    let array = serde_json::to_string(&rows).unwrap();
    let lines: String = rows.iter().map(|r| format!("{r}\n")).collect();
    let from_csv = parse_information_schema_columns_str(COLUMNS_CSV, "columns.csv").unwrap();
    let from_array = parse_information_schema_columns_str(&array, "columns.json").unwrap();
    let from_lines = parse_information_schema_columns_str(&lines, "columns.jsonl").unwrap();
    assert_eq!(from_csv.tables(), from_array.tables());
    assert_eq!(from_csv.tables(), from_lines.tables());
    assert_eq!(
        from_csv.tables()["proj.raw.orders"]
            .keys()
            .collect::<Vec<_>>(),
        ["order_id", "customer_id", "amount", "status"]
    );
    assert_eq!(
        from_csv.datasets().iter().collect::<Vec<_>>(),
        ["proj.mart", "proj.raw"]
    );

    // and from a file, by suffix
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("columns.jsonl");
    std::fs::write(&path, &lines).unwrap();
    let from_file = read_information_schema_columns(&path).unwrap();
    assert_eq!(from_file.tables(), from_csv.tables());
    assert_eq!(from_file.source(), "columns.jsonl");
}

#[test]
fn unqualified_columns_resolve_against_the_snapshot() {
    let jobs = history(&[job(
        "j1",
        "CREATE_TABLE_AS_SELECT",
        "CREATE OR REPLACE TABLE `proj.mart.sales` AS \
         SELECT o.order_id, amount, region FROM `proj.raw.orders` o \
         JOIN `proj.raw.customers` c ON o.customer_id = c.customer_id",
        Some("proj.mart.sales"),
    )]);
    let without = with_jobs(&Pipeline::default(), std::slice::from_ref(&jobs));
    for column in ["amount", "region"] {
        let r = record(&without, "proj.mart.sales", column);
        assert_eq!(r.status, LineageStatus::Unknown);
        assert_eq!(r.reason.as_deref(), Some("unresolved_column"));
    }

    let with = with_jobs(
        &Pipeline::default().with_warehouse_schema(snapshot()),
        &[jobs],
    );
    let amount = record(&with, "proj.mart.sales", "amount");
    assert_eq!(amount.status, LineageStatus::Traced);
    assert_eq!(
        amount.sources.iter().cloned().collect::<Vec<_>>(),
        [ColumnRef::new("proj.raw.orders", "amount")]
    );
    let region = record(&with, "proj.mart.sales", "region");
    assert_eq!(
        region.sources.iter().cloned().collect::<Vec<_>>(),
        [ColumnRef::new("proj.raw.customers", "region")]
    );
    let trace = with.trace_column(&ColumnRef::new("proj.mart.sales", "region"));
    assert!(trace.complete(), "{:?}", trace.unknown);
}

#[test]
fn the_snapshot_breaks_ambiguity_only_where_one_input_has_the_column() {
    let sql = "CREATE TABLE proj.mart.joined AS \
               SELECT region, status FROM proj.raw.orders o \
               JOIN proj.raw.customers c USING (customer_id)";
    let without = Pipeline::from_sql(sql);
    assert_eq!(
        record(&without, "proj.mart.joined", "region")
            .reason
            .as_deref(),
        Some("unresolved_column")
    );
    let with = Pipeline::from_sql(sql).with_warehouse_schema(snapshot());
    // only customers has region
    let region = record(&with, "proj.mart.joined", "region");
    assert_eq!(region.status, LineageStatus::Traced);
    assert!(region
        .sources
        .contains(&ColumnRef::new("proj.raw.customers", "region")));
    // both have status: BigQuery rejects the query, and lineage keeps it ambiguous
    let status = record(&with, "proj.mart.joined", "status");
    assert_eq!(status.reason.as_deref(), Some("ambiguous_column"));
}

#[test]
fn a_dropped_source_is_missing_only_in_datasets_the_snapshot_covers() {
    let jobs = history(&[
        job(
            "j1",
            "CREATE_TABLE_AS_SELECT",
            "CREATE OR REPLACE TABLE `proj.mart.refund_view` AS \
             SELECT r.refund_id, r.amount FROM `proj.raw.refunds` r",
            Some("proj.mart.refund_view"),
        ),
        job(
            "j2",
            "CREATE_TABLE_AS_SELECT",
            "CREATE OR REPLACE TABLE `proj.mart.event_view` AS \
             SELECT e.event_id FROM `proj.events.clicks` e",
            Some("proj.mart.event_view"),
        ),
        job(
            "j3",
            "CREATE_TABLE_AS_SELECT",
            "CREATE OR REPLACE TABLE `proj.mart.all_refunds` AS SELECT * FROM `proj.raw.refunds`",
            Some("proj.mart.all_refunds"),
        ),
        // written by a loaded job, though the snapshot does not list it
        job(
            "j4",
            "CREATE_TABLE_AS_SELECT",
            "CREATE OR REPLACE TABLE `proj.raw.staged` AS SELECT order_id FROM `proj.raw.orders`",
            Some("proj.raw.staged"),
        ),
        job(
            "j5",
            "CREATE_TABLE_AS_SELECT",
            "CREATE OR REPLACE TABLE `proj.mart.from_staged` AS SELECT order_id FROM `proj.raw.staged`",
            Some("proj.mart.from_staged"),
        ),
    ]);
    let p = with_jobs(
        &Pipeline::default().with_warehouse_schema(snapshot()),
        &[jobs],
    );

    // raw is covered and has no refunds table
    let amount = record(&p, "proj.mart.refund_view", "amount");
    assert_eq!(amount.status, LineageStatus::Unknown);
    assert_eq!(amount.reason.as_deref(), Some("source_table_missing"));
    let trace = p.trace_column(&ColumnRef::new("proj.mart.refund_view", "amount"));
    assert!(!trace.complete());
    assert_eq!(
        p.missing_source_tables()["proj.mart.refund_view"]
            .iter()
            .collect::<Vec<_>>(),
        ["proj.raw.refunds"]
    );
    let codes_of = codes(&p, "proj.mart.refund_view");
    assert!(codes_of.contains(&"source_table_missing".to_string()));
    assert!(!codes_of.contains(&"external_tables".to_string()));
    let gap = p
        .completeness()
        .gaps
        .into_iter()
        .find(|g| g.code == "source_table_missing")
        .expect("a gap");
    assert!(gap.blocking && gap.message.contains("proj.raw.refunds"));

    // a `*` over it is missing too, not an unexpanded star
    let star = record(&p, "proj.mart.all_refunds", "*");
    assert_eq!(star.reason.as_deref(), Some("source_table_missing"));
    assert!(!codes(&p, "proj.mart.all_refunds").contains(&"unexpanded_star".to_string()));

    // events is not in the snapshot at all: nothing is claimed about it
    let event = record(&p, "proj.mart.event_view", "event_id");
    assert_ne!(event.reason.as_deref(), Some("source_table_missing"));
    assert!(!p
        .missing_source_tables()
        .contains_key("proj.mart.event_view"));
    assert!(codes(&p, "proj.mart.event_view").contains(&"external_tables".to_string()));

    // a table a loaded job writes is never missing
    assert_eq!(
        record(&p, "proj.mart.from_staged", "order_id").status,
        LineageStatus::Traced
    );

    // covering an empty dataset makes its absent tables missing
    let mut covered = snapshot();
    covered.cover_dataset("proj.events");
    let mut q = p.clone();
    q.set_warehouse_schema(Some(covered));
    assert_eq!(
        record(&q, "proj.mart.event_view", "event_id")
            .reason
            .as_deref(),
        Some("source_table_missing")
    );

    // without a snapshot nothing is missing
    let mut none = p.clone();
    none.set_warehouse_schema(None);
    assert!(none.missing_source_tables().is_empty());
    assert_ne!(
        record(&none, "proj.mart.refund_view", "amount")
            .reason
            .as_deref(),
        Some("source_table_missing")
    );
}

#[test]
fn a_scripts_own_create_beats_the_snapshot_when_expanding_a_star() {
    // the snapshot shows today's columns; the script defined the table with two
    let today = "table_catalog,table_schema,table_name,column_name,ordinal_position\n\
                 proj,work,daily,day,1\nproj,work,daily,orders,2\nproj,work,daily,added_later,3\n";
    let snapshot = parse_information_schema_columns_str(today, "today.csv").unwrap();
    let jobs = history(&[
        job(
            "build",
            "SCRIPT",
            "CREATE TABLE IF NOT EXISTS `proj.work.daily` (day DATE, orders INT64);\n\
             CREATE OR REPLACE TABLE `proj.mart.daily_copy` AS SELECT * FROM `proj.work.daily`;",
            None,
        ),
        job(
            "other",
            "CREATE_TABLE_AS_SELECT",
            "CREATE OR REPLACE TABLE `proj.mart.raw_copy` AS SELECT * FROM `proj.raw.customers`",
            Some("proj.mart.raw_copy"),
        ),
    ]);
    let mut merged = snapshot.clone();
    merged.merge(self::snapshot());
    let p = with_jobs(&Pipeline::default().with_warehouse_schema(merged), &[jobs]);
    assert_eq!(
        p.output_columns("proj.mart.daily_copy"),
        ["day", "orders"],
        "the script's CREATE wins"
    );
    let expansions = &p.schema_expansions()["proj.mart.daily_copy"];
    assert_eq!(
        expansions,
        &[SchemaExpansion {
            table: "proj.work.daily".into(),
            kind: ExpansionKind::Star,
            columns: vec!["day".into(), "orders".into()],
            origin: SchemaOrigin::Script,
            captured_at: None,
        }]
    );
    // a star over a table no loaded SQL defines expands from the snapshot
    assert_eq!(
        p.output_columns("proj.mart.raw_copy"),
        ["customer_id", "region", "status"]
    );
    let from_snapshot = &p.schema_expansions()["proj.mart.raw_copy"][0];
    assert_eq!(from_snapshot.origin, SchemaOrigin::Snapshot);
    assert_eq!(from_snapshot.table, "proj.raw.customers");
    assert_eq!(from_snapshot.kind, ExpansionKind::Star);
    assert!(!codes(&p, "proj.mart.raw_copy").contains(&"unexpanded_star".to_string()));
}

#[test]
fn a_star_expanded_from_the_snapshot_says_when_it_was_captured() {
    let p = Pipeline::from_sql(
        "CREATE TABLE proj.mart.orders_copy AS SELECT * EXCEPT (status) FROM proj.raw.orders",
    )
    .with_warehouse_schema(snapshot());
    assert_eq!(
        p.output_columns("proj.mart.orders_copy"),
        ["order_id", "customer_id", "amount"]
    );
    let used = &p.schema_expansions()["proj.mart.orders_copy"][0];
    assert_eq!(used.origin, SchemaOrigin::Snapshot);
    assert_eq!(used.captured_at.as_deref(), Some("2026-12-01T06:00:00Z"));
    assert_eq!(
        used.columns,
        ["order_id", "customer_id", "amount", "status"]
    );
    let json = serde_json::to_value(used).unwrap();
    assert_eq!(json["origin"], "snapshot");
    assert_eq!(json["kind"], "star");

    // a declared source schema wins over the snapshot
    let declared = Pipeline::from_sql_with_schema(
        "CREATE TABLE proj.mart.orders_copy AS SELECT * FROM proj.raw.orders",
        Some(&SchemaFile::parse_ddl("CREATE TABLE proj.raw.orders (order_id INT64)").unwrap()),
    )
    .with_warehouse_schema(snapshot());
    assert_eq!(
        declared.output_columns("proj.mart.orders_copy"),
        ["order_id"]
    );
    assert_eq!(
        declared.schema_expansions()["proj.mart.orders_copy"][0].origin,
        SchemaOrigin::Declared
    );
}

#[test]
fn insert_without_a_column_list_maps_by_position() {
    let jobs = history(&[
        job(
            "fill",
            "INSERT",
            "INSERT INTO `proj.mart.order_totals` SELECT order_id, amount FROM `proj.raw.orders`",
            Some("proj.mart.order_totals"),
        ),
        job(
            "bad",
            "INSERT",
            "INSERT INTO `proj.mart.order_totals_wide` SELECT order_id, amount, status FROM `proj.raw.orders`",
            Some("proj.mart.order_totals_wide"),
        ),
    ]);
    // nothing lists the table's columns: the selected names are taken as them, as an assumption
    let without = with_jobs(&Pipeline::default(), std::slice::from_ref(&jobs));
    assert_eq!(
        record(&without, "proj.mart.order_totals", "amount").sources,
        [ColumnRef::new("proj.raw.orders", "amount")].into()
    );
    let assumed = &without.schema_expansions()["proj.mart.order_totals"][0];
    assert_eq!(
        (assumed.kind, assumed.origin),
        (ExpansionKind::InsertByName, SchemaOrigin::Model)
    );
    assert!(codes(&without, "proj.mart.order_totals").contains(&"insert_columns_by_name".into()));

    // the wide table exists with two columns
    let mut snap = snapshot();
    snap.merge(
        parse_information_schema_columns_str(
            "table_catalog,table_schema,table_name,column_name,ordinal_position\n\
             proj,mart,order_totals_wide,order_ref,1\nproj,mart,order_totals_wide,total,2\n",
            "more.csv",
        )
        .unwrap(),
    );
    let p = with_jobs(&Pipeline::default().with_warehouse_schema(snap), &[jobs]);
    let total = record(&p, "proj.mart.order_totals", "total");
    assert_eq!(total.status, LineageStatus::Traced);
    assert_eq!(
        total.sources.iter().cloned().collect::<Vec<_>>(),
        [ColumnRef::new("proj.raw.orders", "amount")]
    );
    assert_eq!(total.transform, Transform::Rename);
    assert_eq!(
        record(&p, "proj.mart.order_totals", "order_ref").sources,
        [ColumnRef::new("proj.raw.orders", "order_id")].into()
    );
    let used = &p.schema_expansions()["proj.mart.order_totals"][0];
    assert_eq!(
        (used.kind, used.origin),
        (ExpansionKind::InsertColumns, SchemaOrigin::Snapshot)
    );

    // three selected columns, two in the table: a clear reason, no guess
    let wide = record(&p, "proj.mart.order_totals_wide", "*");
    assert_eq!(wide.reason.as_deref(), Some("insert_column_count_mismatch"));
    let diagnostic = p
        .all_diagnostics()
        .into_iter()
        .find(|d| d.code == "insert_column_count_mismatch")
        .unwrap();
    assert!(diagnostic.message.contains("selects 3") && diagnostic.message.contains("has 2"));
}

#[test]
fn load_options_carry_the_snapshot_into_a_project() {
    let files: BTreeMap<String, String> = [
        (
            "workflow_settings.yaml",
            "defaultProject: proj\ndefaultDataset: mart\n",
        ),
        (
            "definitions/sales.sqlx",
            "config { type: \"table\" }\n\
             SELECT amount, region FROM raw.orders JOIN raw.customers USING (customer_id)",
        ),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let options = LoadOptions::default().with_warehouse_schema(snapshot());
    let p = load_from_files_with(&files, &options).unwrap();
    assert!(p.warehouse_schema.is_some());
    // `raw.orders` takes the project's default project
    assert_eq!(
        record(&p, "proj.mart.sales", "amount").sources,
        [ColumnRef::new("raw.orders", "amount")].into()
    );
    assert_eq!(
        record(&p, "proj.mart.sales", "region").status,
        LineageStatus::Traced
    );
}

#[test]
fn job_history_pipeline_traces_end_to_end_with_a_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("columns.csv");
    std::fs::write(&path, COLUMNS_CSV).unwrap();
    let snapshot = read_information_schema_columns(&path)
        .unwrap()
        .with_captured_at("2026-12-01");
    let jobs = history(&[
        job(
            "stage",
            "CREATE_TABLE_AS_SELECT",
            "CREATE OR REPLACE TABLE `proj.staging.orders` AS SELECT * FROM `proj.raw.orders` WHERE status = 'paid'",
            Some("proj.staging.orders"),
        ),
        job(
            "report",
            "CREATE_TABLE_AS_SELECT",
            "CREATE OR REPLACE TABLE `proj.mart.revenue_by_region` AS \
             SELECT region, SUM(amount) AS revenue FROM `proj.staging.orders` \
             JOIN `proj.raw.customers` USING (customer_id) GROUP BY region",
            Some("proj.mart.revenue_by_region"),
        ),
    ]);
    let p = with_jobs(
        &Pipeline::default().with_warehouse_schema(snapshot),
        &[jobs],
    );
    let trace = p.trace_column(&ColumnRef::new("proj.mart.revenue_by_region", "revenue"));
    assert!(trace.complete(), "{:?}", trace.unknown);
    assert_eq!(
        trace.sources.iter().cloned().collect::<Vec<_>>(),
        [ColumnRef::new("proj.raw.orders", "amount")]
    );
    let jobs_on_the_way: Vec<Option<&str>> =
        trace.hops.iter().map(|h| h.job_id.as_deref()).collect();
    assert_eq!(jobs_on_the_way, [Some("report"), Some("stage")]);
    let region = p.trace_column(&ColumnRef::new("proj.mart.revenue_by_region", "region"));
    assert!(region.complete(), "{:?}", region.unknown);
    assert!(region
        .sources
        .contains(&ColumnRef::new("proj.raw.customers", "region")));
    // the staging star was expanded from the snapshot, and the report says when it was captured
    let staged = &p.schema_expansions()["proj.staging.orders"][0];
    assert_eq!(staged.captured_at.as_deref(), Some("2026-12-01"));
    // nothing in the report is unresolved
    assert!(p
        .lineage_report()
        .iter()
        .all(|row| row["status"] != "unknown"));
}
