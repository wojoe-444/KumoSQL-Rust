//! A warehouse column-lineage table from a job-history export, a schema snapshot and roots.
//!
//! Run with `cargo run -p kumosql-pipeline --example warehouse_lineage` to build the table from
//! the small in-memory history below and print it. Nothing is read or written and no connection
//! is opened.
//!
//! To use your own exports (see `docs/warehouse-lineage.md` for the queries):
//!
//! ```text
//! cargo run -p kumosql-pipeline --example warehouse_lineage -- \
//!     --jobs jobs.jsonl --columns columns.csv --root 'my-project.raw.*' \
//!     --start 2026-11-01 --end 2026-12-01 \
//!     --columns-out lineage_columns.csv --tables-out lineage_tables.csv
//! ```
//!
//! Only the files named are read, and only the `--columns-out` / `--tables-out` files are
//! written (created or replaced).

use kumosql_pipeline::job_sql::parse_job_history_str;
use kumosql_pipeline::loader::parse_information_schema_columns_str;
use kumosql_pipeline::{HistoryWindow, LineageTable, LineageTableInputs, RootSet};

const HISTORY: &str = r#"{"job_id": "build_orders", "start_time": "2026-11-02T06:00:00Z", "end_time": "2026-11-02T06:04:00Z", "project_id": "shop", "statement_type": "SCRIPT", "query": "CREATE TEMP TABLE paid AS SELECT order_id, amount FROM shop.raw.orders WHERE status = 'paid';\nCREATE OR REPLACE TABLE shop.mart.orders AS SELECT order_id, amount * 100 AS amount_cents FROM paid;"}
{"job_id": "build_revenue", "start_time": "2026-11-02T07:00:00Z", "end_time": "2026-11-02T07:01:00Z", "project_id": "shop", "statement_type": "SELECT", "destination_table": "shop.mart.revenue", "query": "SELECT SUM(o.amount_cents) * f.rate AS revenue FROM shop.mart.orders o CROSS JOIN shop.reference.fx f GROUP BY f.rate"}"#;

const COLUMNS: &str = "table_catalog,table_schema,table_name,column_name,ordinal_position\n\
shop,raw,orders,order_id,1\nshop,raw,orders,amount,2\nshop,raw,orders,status,3\n\
shop,reference,fx,rate,1\n";

struct Args {
    jobs: Vec<String>,
    columns: Option<String>,
    roots: Vec<String>,
    start: Option<String>,
    end: Option<String>,
    columns_out: Option<String>,
    tables_out: Option<String>,
}

fn args() -> Args {
    let mut out = Args {
        jobs: Vec::new(),
        columns: None,
        roots: Vec::new(),
        start: None,
        end: None,
        columns_out: None,
        tables_out: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let value = it.next().unwrap_or_else(|| panic!("{flag} needs a value"));
        match flag.as_str() {
            "--jobs" => out.jobs.push(value),
            "--columns" => out.columns = Some(value),
            "--root" => out.roots.push(value),
            "--start" => out.start = Some(value),
            "--end" => out.end = Some(value),
            "--columns-out" => out.columns_out = Some(value),
            "--tables-out" => out.tables_out = Some(value),
            other => panic!("unknown flag {other}"),
        }
    }
    out
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = args();
    let mut window = HistoryWindow::unbounded();
    if let Some(start) = &args.start {
        window = window.with_start(start);
    }
    if let Some(end) = &args.end {
        window = window.with_end(end);
    }
    let inputs = if args.jobs.is_empty() {
        // the built-in example
        LineageTableInputs::new()
            .with_job_history(parse_job_history_str(HISTORY, "example.jsonl")?)
            .with_warehouse_schema(parse_information_schema_columns_str(
                COLUMNS,
                "columns.csv",
            )?)
            .with_roots(RootSet::from_patterns(["shop.raw.*"]))
            .with_window(HistoryWindow::new("2026-11-01", "2026-12-01"))
    } else {
        let columns = args.columns.as_deref().map(std::path::Path::new);
        LineageTableInputs::from_files(&args.jobs, columns)?
            .with_roots(RootSet::from_patterns(&args.roots))
            .with_window(window)
    };
    let table: LineageTable = inputs.build();

    for row in &table.columns {
        println!(
            "{}.{} <- {} (job {}, ended {}) complete={} {}",
            row.table,
            row.column,
            row.sources
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
                .join(", "),
            row.writer_job_id.as_deref().unwrap_or("-"),
            row.writer_last_end_time.as_deref().unwrap_or("-"),
            row.complete,
            row.incomplete_kinds.join(" "),
        );
        for step in &row.chain {
            println!(
                "    {:>2} {}.{} [{}]",
                step.depth, step.table, step.column, step.lifecycle
            );
        }
    }
    for t in &table.tables {
        println!("table {} {}: {}", t.table, t.status.code(), t.detail);
    }
    println!(
        "{} rows, {} complete, {} tables",
        table.summary.column_rows, table.summary.complete_rows, table.summary.tables
    );

    if let Some(path) = &args.columns_out {
        table.write_columns_file(path)?;
    }
    if let Some(path) = &args.tables_out {
        table.write_tables_file(path)?;
    }
    Ok(())
}
