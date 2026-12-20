//! A whole warehouse column-lineage table built from a job-history export, an
//! `INFORMATION_SCHEMA.COLUMNS` snapshot and caller roots (see `kumosql_pipeline::lineage_table`).

use std::collections::BTreeSet;
use std::time::Instant;

use kumosql_pipeline::job_sql::{parse_job_history_str, script_table_key};
use kumosql_pipeline::loader::parse_information_schema_columns_str;
use kumosql_pipeline::*;

/// One `INFORMATION_SCHEMA.JOBS` row as JSON lines, with the columns the guide asks for.
pub(crate) fn job(id: &str, end: &str, kind: &str, destination: &str, query: &str) -> String {
    // each job starts ten minutes before it ends
    let start = end.replace(":10:00Z", ":00:00Z");
    serde_json::json!({
        "job_id": id,
        "creation_time": start,
        "start_time": start,
        "end_time": end,
        "project_id": "acme",
        "statement_type": kind,
        "destination_table": destination,
        "parent_job_id": null,
        "state": "DONE",
        "error_result": null,
        "query": query,
    })
    .to_string()
}

pub(crate) fn history() -> String {
    [
        // a script: temporary table -> intermediate table (dropped) -> mart
        job(
            "daily_orders",
            "2026-11-10T06:10:00Z",
            "SCRIPT",
            "",
            "CREATE TEMP TABLE base AS SELECT order_id, customer_id, amount FROM acme.raw.orders WHERE status = 'done';\n\
             CREATE OR REPLACE TABLE acme.work.enriched AS SELECT b.order_id, b.amount, c.region FROM base b JOIN acme.raw.customers c USING (customer_id);\n\
             CREATE OR REPLACE TABLE acme.mart.orders_daily AS SELECT region, SUM(amount) AS revenue FROM acme.work.enriched GROUP BY region;\n\
             DROP TABLE acme.work.enriched;\n",
        ),
        // two writers of one table: a rebuild and a later append
        job(
            "sales_rebuild",
            "2026-11-05T06:10:00Z",
            "CREATE_TABLE_AS_SELECT",
            "acme.mart.sales",
            "CREATE OR REPLACE TABLE acme.mart.sales AS SELECT order_id, amount FROM acme.raw.orders",
        ),
        job(
            "sales_refunds",
            "2026-11-12T06:10:00Z",
            "INSERT",
            "acme.mart.sales",
            "INSERT INTO acme.mart.sales (order_id, amount) SELECT order_id, -refund_amount FROM acme.raw.refunds",
        ),
        // a job that only removes rows of it
        job(
            "sales_purge",
            "2026-11-13T06:10:00Z",
            "DELETE",
            "acme.mart.sales",
            "DELETE FROM acme.mart.sales WHERE amount = 0",
        ),
        // a table only a MERGE writes
        job(
            "merge_customers",
            "2026-11-14T06:10:00Z",
            "MERGE",
            "acme.mart.customer_dim",
            "MERGE acme.mart.customer_dim d USING acme.raw.customers s ON d.customer_id = s.customer_id \
             WHEN MATCHED THEN UPDATE SET region = s.region \
             WHEN NOT MATCHED THEN INSERT (customer_id, region) VALUES (s.customer_id, s.region)",
        ),
        // a SELECT * the snapshot expands
        job(
            "copy_customers",
            "2026-11-15T06:10:00Z",
            "CREATE_TABLE_AS_SELECT",
            "acme.staging.customers_copy",
            "CREATE OR REPLACE TABLE acme.staging.customers_copy AS SELECT * FROM acme.raw.customers",
        ),
        // a source the snapshot shows is gone
        job(
            "legacy",
            "2026-11-16T06:10:00Z",
            "CREATE_TABLE_AS_SELECT",
            "acme.mart.legacy",
            "CREATE OR REPLACE TABLE acme.mart.legacy AS SELECT customer_id, name FROM acme.staging.old_customers",
        ),
        // a read-only table nothing in the window writes
        job(
            "sales_fx",
            "2026-11-17T06:10:00Z",
            "CREATE_TABLE_AS_SELECT",
            "acme.mart.sales_fx",
            "CREATE OR REPLACE TABLE acme.mart.sales_fx AS SELECT s.order_id, s.amount * r.rate AS amount_usd FROM acme.mart.sales s CROSS JOIN acme.reference.fx_rates r",
        ),
        // a SELECT * temporary table over a table another loaded job builds with CREATE ... AS
        job(
            "copy_daily",
            "2026-11-18T06:10:00Z",
            "SCRIPT",
            "",
            "CREATE TEMP TABLE d AS SELECT * FROM acme.mart.orders_daily;\n\
             CREATE OR REPLACE TABLE acme.mart.orders_daily_copy AS SELECT region, revenue FROM d;\n",
        ),
    ]
    .join("\n")
}

const COLUMNS: &str = "\
table_catalog,table_schema,table_name,column_name,ordinal_position,data_type
acme,raw,orders,order_id,1,INT64
acme,raw,orders,customer_id,2,INT64
acme,raw,orders,amount,3,NUMERIC
acme,raw,orders,status,4,STRING
acme,raw,customers,customer_id,1,INT64
acme,raw,customers,region,2,STRING
acme,raw,customers,name,3,STRING
acme,raw,refunds,order_id,1,INT64
acme,raw,refunds,refund_amount,2,NUMERIC
acme,staging,customers_copy,customer_id,1,INT64
acme,reference,fx_rates,currency,1,STRING
acme,reference,fx_rates,rate,2,NUMERIC
";

pub(crate) fn inputs() -> LineageTableInputs {
    let snapshot = parse_information_schema_columns_str(COLUMNS, "columns.csv")
        .unwrap()
        .with_captured_at("2026-12-01T00:00:00Z");
    LineageTableInputs::new()
        .with_job_history(parse_job_history_str(&history(), "jobs.jsonl").unwrap())
        .with_warehouse_schema(snapshot)
        .with_roots(RootSet::from_patterns(["acme.raw.*"]))
        .with_window(HistoryWindow::new(
            "2026-11-01T00:00:00Z",
            "2026-12-01T00:00:00Z",
        ))
}

fn rows<'a>(table: &'a LineageTable, key: &str, column: &str) -> Vec<&'a LineageColumnRow> {
    table
        .columns
        .iter()
        .filter(|r| r.table == key && r.column == column)
        .collect()
}

fn one<'a>(table: &'a LineageTable, key: &str, column: &str) -> &'a LineageColumnRow {
    let found = rows(table, key, column);
    assert_eq!(found.len(), 1, "{key}.{column}: {found:#?}");
    found[0]
}

#[test]
fn a_script_chain_traces_through_temporary_and_dropped_intermediates_to_roots() {
    let table = inputs().build();
    let revenue = one(&table, "acme.mart.orders_daily", "revenue");
    assert_eq!(revenue.writer_job_id.as_deref(), Some("daily_orders"));
    assert_eq!(
        revenue.writer_last_end_time.as_deref(),
        Some("2026-11-10T06:10:00.000000Z")
    );
    assert_eq!(revenue.statement_kind.as_deref(), Some("create_table"));
    assert_eq!(revenue.statements, [3]);
    assert_eq!(revenue.transform, Transform::Aggregated);
    assert_eq!(
        revenue.sources,
        [ColumnRef::new("acme.work.enriched", "amount")]
    );
    assert!(revenue.complete, "{:#?}", revenue.incomplete);
    assert!(revenue.incomplete_kinds.is_empty());
    assert_eq!(revenue.roots_reached, ["acme.raw.orders"]);

    // the chain, nearest first: the dropped intermediate, then the script's temporary table
    let base = script_table_key("acme", "daily_orders", "base");
    let chain: Vec<(usize, &str, TableLifecycle)> = revenue
        .chain
        .iter()
        .map(|s| (s.depth, s.table.as_str(), s.lifecycle))
        .collect();
    assert_eq!(
        chain,
        [
            (1, "acme.work.enriched", TableLifecycle::Dropped),
            (2, base.as_str(), TableLifecycle::Temporary),
        ]
    );
    assert!(revenue
        .chain
        .iter()
        .all(|s| s.job_id.as_deref() == Some("daily_orders")));
    assert_eq!(
        revenue.ends,
        [LineageEnd {
            table: "acme.raw.orders".into(),
            column: "amount".into(),
            field: None,
            end: EndKind::Root,
            reason: None,
        }]
    );
    // the temporary table's WHERE is a filter of the lineage
    assert!(revenue
        .filters
        .iter()
        .any(|f| f.table == base && f.filter.condition.contains("status")));

    let enriched = table.table("acme.work.enriched").unwrap();
    assert_eq!(enriched.status, TableStatusKind::Dropped);
    assert_eq!(enriched.lifecycle, Some(TableLifecycle::Dropped));
    let temp = table.table(&base).unwrap();
    assert_eq!(temp.status, TableStatusKind::Temporary);
    assert!(temp.column_rows > 0);
    let root = table.table("acme.raw.orders").unwrap();
    assert_eq!(root.status, TableStatusKind::Root);
    assert_eq!(root.root_pattern.as_deref(), Some("acme.raw.*"));
}

#[test]
fn a_table_with_two_writers_has_a_row_set_per_writer() {
    let table = inputs().build();
    let amount = rows(&table, "acme.mart.sales", "amount");
    let writers: Vec<(&str, &str, &str)> = amount
        .iter()
        .map(|r| {
            (
                r.writer_job_id.as_deref().unwrap(),
                r.statement_kind.as_deref().unwrap(),
                r.writer_last_end_time.as_deref().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        writers,
        [
            (
                "sales_rebuild",
                "create_table",
                "2026-11-05T06:10:00.000000Z"
            ),
            ("sales_refunds", "insert", "2026-11-12T06:10:00.000000Z"),
        ]
    );
    assert_eq!(
        amount[0].sources,
        [ColumnRef::new("acme.raw.orders", "amount")]
    );
    assert_eq!(
        amount[1].sources,
        [ColumnRef::new("acme.raw.refunds", "refund_amount")]
    );
    for row in &amount {
        assert_eq!(row.view, RowKind::Writer);
        assert_eq!((row.writers_total, row.writers_traced), (3, 3));
        assert!(!row.writers_untraced);
        assert!(row.complete, "{:#?}", row.incomplete);
        assert_eq!(row.writer_runs, Some(1));
        // the DELETE of another job scopes every writer's rows
        assert!(
            row.row_scope
                .iter()
                .any(|f| f.condition.contains("amount = 0")),
            "{:#?}",
            row.row_scope
        );
    }
    let sales = table.table("acme.mart.sales").unwrap();
    assert_eq!(sales.status, TableStatusKind::Produced);
    let jobs: BTreeSet<&str> = sales
        .writers
        .iter()
        .filter_map(|w| w.job_id.as_deref())
        .collect();
    assert_eq!(
        jobs,
        BTreeSet::from(["sales_purge", "sales_rebuild", "sales_refunds"])
    );
    assert_eq!(
        sales.last_end_time.as_deref(),
        Some("2026-11-13T06:10:00.000000Z")
    );

    // the unioned view: one row per column with both writers' sources
    let union = inputs().with_rows(RowView::Union).build();
    let unioned = one(&union, "acme.mart.sales", "amount");
    assert_eq!(unioned.view, RowKind::Union);
    assert_eq!(unioned.writer_job_id, None);
    let sources: BTreeSet<&str> = unioned.sources.iter().map(|s| s.table.as_str()).collect();
    assert_eq!(
        sources,
        BTreeSet::from(["acme.raw.orders", "acme.raw.refunds"])
    );
    let both = inputs().with_rows(RowView::Both).build();
    assert_eq!(rows(&both, "acme.mart.sales", "amount").len(), 3);
}

#[test]
fn merge_only_and_star_tables_have_rows() {
    let table = inputs().build();
    let region = one(&table, "acme.mart.customer_dim", "region");
    assert_eq!(region.writer_job_id.as_deref(), Some("merge_customers"));
    assert_eq!(region.statement_kind.as_deref(), Some("merge"));
    assert!(region
        .sources
        .contains(&ColumnRef::new("acme.raw.customers", "region")));
    assert!(region.complete, "{:#?}", region.incomplete);

    // SELECT * expanded from the snapshot: the row says so, with the capture time
    let name = one(&table, "acme.staging.customers_copy", "name");
    assert_eq!(name.sources, [ColumnRef::new("acme.raw.customers", "name")]);
    let star = &name.expansions[0];
    assert_eq!(star.model, "acme.staging.customers_copy");
    assert_eq!(star.expansion.kind, ExpansionKind::Star);
    assert_eq!(star.expansion.origin, SchemaOrigin::Snapshot);
    assert_eq!(
        star.expansion.captured_at.as_deref(),
        Some("2026-12-01T00:00:00Z")
    );
}

#[test]
fn a_star_temporary_table_over_another_jobs_table_is_a_hop() {
    let table = inputs().build();
    let revenue = one(&table, "acme.mart.orders_daily_copy", "revenue");
    let d = script_table_key("acme", "copy_daily", "d");
    assert_eq!(revenue.sources, [ColumnRef::new(d.clone(), "revenue")]);
    assert_eq!(revenue.chain[0].table, d);
    assert_eq!(revenue.chain[0].lifecycle, TableLifecycle::Temporary);
    assert!(revenue
        .chain
        .iter()
        .any(|s| s.table == "acme.mart.orders_daily"));
    assert!(revenue.complete, "{:#?}", revenue.incomplete);
    // the temporary table's * was expanded from the other job's output columns
    assert!(revenue.expansions.iter().any(|e| e.model == d
        && e.expansion.table == "acme.mart.orders_daily"
        && e.expansion.origin == SchemaOrigin::Model));
    let pipeline = inputs().pipeline();
    assert!(pipeline
        .all_diagnostics()
        .iter()
        .all(|d| d.code != "job_temp_table_inlined"));
}

#[test]
fn gaps_are_typed_and_tables_without_writers_say_why() {
    let table = inputs().build();
    // a source the snapshot shows does not exist
    let name = one(&table, "acme.mart.legacy", "name");
    assert!(!name.complete);
    assert_eq!(name.incomplete_kinds, ["source_missing"]);
    assert_eq!(name.incomplete[0].table, "acme.mart.legacy");
    assert_eq!(
        table.table("acme.staging.old_customers").unwrap().status,
        TableStatusKind::Missing
    );

    // a read-only table no loaded job writes in the window
    let usd = one(&table, "acme.mart.sales_fx", "amount_usd");
    assert!(!usd.complete);
    assert!(usd.incomplete_kinds.contains(&"no_producer".to_string()));
    let end = usd
        .ends
        .iter()
        .find(|e| e.table == "acme.reference.fx_rates")
        .unwrap();
    assert_eq!(end.end, EndKind::NoProducer);
    let gap = usd
        .incomplete
        .iter()
        .find(|g| g.kind == IncompleteKind::NoProducer)
        .unwrap();
    assert!(
        gap.detail
            .contains("between 2026-11-01T00:00:00.000000Z and 2026-12-01T00:00:00.000000Z"),
        "{}",
        gap.detail
    );
    // the trace through the two-writer table still reaches both roots
    assert!(usd.roots_reached.contains(&"acme.raw.refunds".to_string()));
    let fx = table.table("acme.reference.fx_rates").unwrap();
    assert_eq!(fx.status, TableStatusKind::NoWriterInWindow);
    assert_eq!(fx.column_rows, 0);
    assert!(fx.detail.contains("2026-11-01"), "{}", fx.detail);
    assert!(fx.readers.contains(&"acme.mart.sales_fx".to_string()));

    // the summary counts what is in the rows
    assert_eq!(table.summary.column_rows, table.columns.len());
    assert_eq!(
        table.summary.complete_rows + table.summary.incomplete_rows,
        table.columns.len()
    );
    assert_eq!(table.summary.rows_by_kind["no_producer"], 1);
    assert_eq!(table.summary.tables_by_status["root"], 3);
    assert_eq!(table.summary.tables_by_status["no_writer_in_window"], 1);
    assert_eq!(table.inputs.jobs, 9);
    assert_eq!(table.inputs.roots, ["acme.raw.*"]);
    assert_eq!(
        table.inputs.snapshot_captured_at.as_deref(),
        Some("2026-12-01T00:00:00Z")
    );
}

#[test]
fn every_referenced_table_has_a_row_and_no_source_is_a_bare_temp_name() {
    let inputs = inputs();
    let pipeline = inputs.pipeline();
    let table = inputs.build();
    let listed: BTreeSet<&str> = table.tables.iter().map(|t| t.table.as_str()).collect();
    for referenced in pipeline.table_statuses(&inputs.options.roots).keys() {
        assert!(listed.contains(referenced.as_str()), "{referenced}");
    }
    for row in &table.columns {
        for t in row
            .sources
            .iter()
            .map(|s| s.table.as_str())
            .chain(row.chain.iter().map(|s| s.table.as_str()))
            .chain(
                row.chain
                    .iter()
                    .flat_map(|s| s.sources.iter().map(|c| c.table.as_str())),
            )
            .chain(row.ends.iter().map(|e| e.table.as_str()))
        {
            assert!(listed.contains(t), "{t} of {}.{}", row.table, row.column);
            assert_eq!(t.split('.').count(), 3, "{t} is not fully qualified");
            assert!(!["base", "d"].contains(&t), "bare temporary table {t}");
        }
    }
    // a table with no column rows says why it has none
    for t in &table.tables {
        if t.column_rows == 0 {
            assert_ne!(t.status, TableStatusKind::Produced, "{}", t.table);
            assert!(!t.detail.is_empty());
        }
    }
}

#[test]
fn targets_limit_rows_and_keep_the_tables_they_reach() {
    let table = inputs()
        .with_targets(TableFilter::matching(["acme.mart.orders_daily"]))
        .build();
    assert!(table
        .columns
        .iter()
        .all(|r| r.table == "acme.mart.orders_daily"));
    let listed: BTreeSet<&str> = table.tables.iter().map(|t| t.table.as_str()).collect();
    assert!(listed.contains("acme.work.enriched"));
    assert!(listed.contains("acme.raw.orders"));
    assert!(!listed.contains("acme.mart.sales"));
}

#[test]
fn exports_round_trip() {
    let table = inputs().with_rows(RowView::Both).build();
    // JSON
    let back = LineageTable::from_json(table.to_json()).unwrap();
    assert_eq!(back, table);
    // JSON lines
    let mut lines = Vec::new();
    table
        .write_columns(ExportFormat::JsonLines, &mut lines)
        .unwrap();
    let text = String::from_utf8(lines).unwrap();
    assert_eq!(text.lines().count(), table.columns.len());
    let rows: Vec<LineageColumnRow> = LineageTable::read_json_lines(&text).unwrap();
    assert_eq!(rows, table.columns);
    // CSV, flat, with the documented header
    let mut csv = Vec::new();
    table.write_columns(ExportFormat::Csv, &mut csv).unwrap();
    let csv = String::from_utf8(csv).unwrap();
    assert_eq!(
        csv.lines().next().unwrap(),
        lineage_table::COLUMN_ROW_FIELDS.join(",")
    );
    assert_eq!(LineageTable::read_columns_csv(&csv).unwrap(), table.columns);
    let mut csv = Vec::new();
    table.write_tables(ExportFormat::Csv, &mut csv).unwrap();
    let csv = String::from_utf8(csv).unwrap();
    assert_eq!(
        csv.lines().next().unwrap(),
        lineage_table::TABLE_ROW_FIELDS.join(",")
    );
    assert_eq!(LineageTable::read_tables_csv(&csv).unwrap(), table.tables);
    // every documented column is a field of the rows
    let first = serde_json::to_value(&table.columns[0]).unwrap();
    let keys: BTreeSet<&str> = first
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let fields: BTreeSet<&str> = lineage_table::COLUMN_ROW_FIELDS.iter().copied().collect();
    assert_eq!(keys, fields);
}

#[test]
fn files_are_read_and_written_only_where_asked() {
    let dir = tempfile::tempdir().unwrap();
    let jobs = dir.path().join("jobs.jsonl");
    let columns = dir.path().join("columns.csv");
    std::fs::write(&jobs, history()).unwrap();
    std::fs::write(&columns, COLUMNS).unwrap();
    let options = LineageTableOptions::new().with_roots(RootSet::from_patterns(["acme.raw.*"]));
    let table = read_lineage_table([&jobs], Some(columns.as_path()), options).unwrap();
    assert_eq!(table.inputs.job_sources, ["jobs.jsonl"]);
    assert_eq!(table.inputs.snapshot_source.as_deref(), Some("columns.csv"));
    assert!(!table.columns.is_empty());
    let before: BTreeSet<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(before.len(), 2);
    let out = dir.path().join("lineage_columns.csv");
    table.write_columns_file(&out).unwrap();
    table
        .write_tables_file(dir.path().join("lineage_tables.jsonl"))
        .unwrap();
    let text = std::fs::read_to_string(&out).unwrap();
    assert_eq!(
        LineageTable::read_columns_csv(&text).unwrap(),
        table.columns
    );
    let after = std::fs::read_dir(dir.path()).unwrap().count();
    assert_eq!(after, 4);
}

#[test]
fn a_project_session_traces_with_roots() {
    let mut session = ProjectSession::new();
    session
        .add(
            "mart.sales",
            "SELECT amount FROM ${ref(\"raw\", \"orders\")}",
        )
        .unwrap();
    let snapshot = session.snapshot();
    let options = TraceOptions::new().with_roots(RootSet::from_patterns(["raw.*"]));
    let trace = snapshot.trace_column_with(&ColumnRef::new("mart.sales", "amount"), &options);
    assert!(trace.complete());
    assert_eq!(
        trace.roots_reached(),
        BTreeSet::from(["raw.orders".to_string()])
    );
}

/// A synthetic warehouse: per chain, a raw table, a script with a temporary table that builds a
/// staging table, and a mart that joins it with the previous chain's staging table.
pub(crate) fn synthetic_history(tables: usize) -> String {
    let mut out = Vec::with_capacity(tables * 2);
    for i in 0..tables {
        out.push(job(
            &format!("stage_{i}"),
            "2026-11-10T06:10:00Z",
            "SCRIPT",
            "",
            &format!(
                "CREATE TEMP TABLE t AS SELECT id, v FROM p.raw.r{i} WHERE v > 0;\n\
                 CREATE OR REPLACE TABLE p.staging.s{i} AS SELECT id, v + 1 AS v FROM t;\n"
            ),
        ));
        let prev = i.saturating_sub(1);
        out.push(job(
            &format!("mart_{i}"),
            "2026-11-11T06:10:00Z",
            "CREATE_TABLE_AS_SELECT",
            &format!("p.mart.m{i}"),
            &format!(
                "CREATE OR REPLACE TABLE p.mart.m{i} AS SELECT a.id, a.v + b.v AS v FROM p.staging.s{i} a JOIN p.staging.s{prev} b USING (id)"
            ),
        ));
    }
    out.join("\n")
}

#[test]
fn a_large_history_builds_in_reasonable_time() {
    let tables: usize = std::env::var("KUMOSQL_LINEAGE_TABLES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(if cfg!(debug_assertions) { 150 } else { 2000 });
    let history = parse_job_history_str(&synthetic_history(tables), "jobs.jsonl").unwrap();
    let started = Instant::now();
    let table = LineageTableInputs::new()
        .with_job_history(history)
        .with_roots(RootSet::from_patterns(["p.raw.*"]))
        .build();
    let elapsed = started.elapsed();
    eprintln!(
        "{tables} chains: {} column rows, {} table rows in {elapsed:?}",
        table.columns.len(),
        table.tables.len()
    );
    // staging (id, v), temporary (id, v), mart (id, v) per chain
    assert_eq!(table.columns.len(), tables * 6);
    assert_eq!(table.summary.complete_rows, table.columns.len());
    // raw, temporary, staging and mart tables
    assert_eq!(table.tables.len(), tables * 4);
    assert!(elapsed.as_secs() < 300, "{tables} chains took {elapsed:?}");
}

#[test]
fn writers_without_text_are_counted_and_flagged() {
    let history = [
        job(
            "audit_build",
            "2026-11-03T06:10:00Z",
            "CREATE_TABLE_AS_SELECT",
            "acme.mart.audit",
            "CREATE OR REPLACE TABLE acme.mart.audit AS SELECT order_id FROM acme.raw.orders",
        ),
        // the history shows this job wrote the table, but has no text for it
        job(
            "audit_backfill",
            "2026-11-04T06:10:00Z",
            "INSERT",
            "acme.mart.audit",
            "",
        ),
    ]
    .join("\n");
    let inputs = LineageTableInputs::new()
        .with_job_history(parse_job_history_str(&history, "jobs.jsonl").unwrap())
        .with_roots(RootSet::from_patterns(["acme.raw.*"]))
        .with_rows(RowView::Both);
    let table = inputs.build();
    let found = rows(&table, "acme.mart.audit", "order_id");
    assert_eq!(found.len(), 2);
    let writer = found.iter().find(|r| r.view == RowKind::Writer).unwrap();
    assert_eq!((writer.writers_total, writer.writers_traced), (2, 1));
    assert!(writer.writers_untraced);
    assert!(writer.complete, "{:#?}", writer.incomplete);
    let union = found.iter().find(|r| r.view == RowKind::Union).unwrap();
    assert!(!union.complete);
    assert_eq!(union.incomplete_kinds, ["writers_untraced"]);
    assert!(union.incomplete[0].detail.contains("audit_backfill"));
    let audit = table.table("acme.mart.audit").unwrap();
    assert_eq!(audit.status, TableStatusKind::Produced);
    assert!(audit.notes.contains(&"writers_untraced".to_string()));
    let untraced = audit.writers.iter().find(|w| !w.traced).unwrap();
    assert_eq!(untraced.job_id.as_deref(), Some("audit_backfill"));
    assert_eq!(untraced.gap.as_deref(), Some("no_query_text"));
}
