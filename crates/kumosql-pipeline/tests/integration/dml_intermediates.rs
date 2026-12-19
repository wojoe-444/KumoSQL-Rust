//! Intermediate tables of scheduled job scripts that are changed by `MERGE`, `UPDATE` and
//! `DELETE`: each is still a hop of its own and the trace continues upstream through it; a group
//! of fills of one table is one step; the calling script's temporary tables read inside an
//! inlined procedure body are hops of their own; `DELETE` and `MERGE ... THEN DELETE` statements
//! inside procedure bodies are row scope; and a temporary table built by `SELECT *` gets a hop
//! once a warehouse schema snapshot or a loaded table definition lists the columns.

use kumosql_pipeline::job_sql::{
    parse_job_history_str, script_steps, script_table_key, with_jobs, JobScript,
};
use kumosql_pipeline::loader::parse_information_schema_columns_str;
use kumosql_pipeline::writers::RowScopeKind;
use kumosql_pipeline::*;
use serde_json::json;

/// A `SCRIPT` parent job and one child job per statement, as a job-history export lists them.
fn script_rows(job_id: &str, time: &str, text: &str) -> Vec<String> {
    let mut rows = vec![json!({
        "job_id": job_id,
        "creation_time": time,
        "project_id": "proj",
        "statement_type": "SCRIPT",
        "query": text,
    })
    .to_string()];
    for (index, statement) in text
        .split(";\n")
        .filter(|s| !s.trim().is_empty())
        .enumerate()
    {
        rows.push(
            json!({
                "job_id": format!("{job_id}_{}", index + 1),
                "parent_job_id": job_id,
                "creation_time": time,
                "project_id": "proj",
                "statement_type": "CREATE_TABLE_AS_SELECT",
                "query": statement,
                "destination_table": {"project_id": "proj", "dataset_id": "_script1f3a", "table_id": "anon"},
            })
            .to_string(),
        );
    }
    rows
}

fn history(scripts: &[(&str, &str, &str)]) -> job_sql::JobSet {
    let rows: Vec<String> = scripts
        .iter()
        .flat_map(|(id, time, text)| script_rows(id, time, text))
        .collect();
    parse_job_history_str(&rows.join("\n"), "history.jsonl").unwrap()
}

fn joined_with(base: &Pipeline, scripts: &[(&str, &str, &str)]) -> Pipeline {
    with_jobs(base, &[history(scripts)])
}

fn joined(scripts: &[(&str, &str, &str)]) -> Pipeline {
    joined_with(&Pipeline::default(), scripts)
}

/// The models the trace passes through, each once, in hop order.
fn models(trace: &ColumnTrace) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for hop in &trace.hops {
        if !found.contains(&hop.model) {
            found.push(hop.model.clone());
        }
    }
    found
}

fn sources(trace: &ColumnTrace) -> Vec<String> {
    trace.sources.iter().map(|s| s.to_string()).collect()
}

fn codes<'p>(p: &'p Pipeline, code: &str) -> Vec<&'p PipelineDiagnostic> {
    p.diagnostics.iter().filter(|d| d.code == code).collect()
}

/// No lineage edge of the pipeline ends at a bare (one-part) table name.
fn assert_no_bare_edges(p: &Pipeline) {
    for (column, record) in p.explain_lineage() {
        for source in &record.sources {
            assert!(
                source.table.contains('.'),
                "{column} reads a bare table: {source}"
            );
        }
    }
}

const BALANCES: &str =
    "CREATE TEMP TABLE latest AS SELECT account_id, opening AS balance FROM staging.accounts;\n\
MERGE latest l USING staging.ledger g ON l.account_id = g.account_id\n\
  WHEN MATCHED AND g.closed THEN DELETE\n\
  WHEN MATCHED THEN UPDATE SET balance = l.balance + g.amount\n\
  WHEN NOT MATCHED THEN INSERT (account_id, balance) VALUES (g.account_id, g.amount);\n\
CREATE OR REPLACE TABLE marts.balances AS SELECT account_id, balance FROM latest;\n";

const SUMMARY: &str =
    "CREATE OR REPLACE TABLE reports.balance_summary AS SELECT SUM(balance) AS total FROM marts.balances;\n";

#[test]
fn a_temporary_table_filled_by_merge_is_a_hop_the_trace_passes_through() {
    let p = joined(&[
        ("balances_job", "2026-11-20T06:00:00Z", BALANCES),
        ("summary_job", "2026-11-20T08:00:00Z", SUMMARY),
    ]);
    let latest = script_table_key("proj", "balances_job", "latest");
    let trace = p.trace_column(&ColumnRef::new("proj.reports.balance_summary", "total"));
    assert_eq!(
        models(&trace),
        [
            "proj.reports.balance_summary".to_string(),
            "proj.marts.balances".to_string(),
            latest.clone()
        ]
    );
    let hop = &trace.hops[2];
    assert_eq!(hop.lifecycle, TableLifecycle::Temporary);
    assert_eq!(hop.job_id.as_deref(), Some("balances_job"));
    // the CREATE and the MERGE build it, as one step
    assert_eq!(hop.statements, [1, 2]);
    assert!(trace.complete(), "{:?}", trace.unknown);
    assert_eq!(
        sources(&trace),
        [
            "proj.staging.accounts.opening",
            "proj.staging.ledger.amount"
        ]
    );

    // the MERGE's match and its THEN DELETE clause are row scope on the temporary table's writer
    let report = p
        .table_writers(&latest)
        .expect("the temporary table's writers");
    assert_eq!(report.writers.len(), 1);
    let scope = &report.writers[0].writer.row_scope;
    let kinds: Vec<RowScopeKind> = scope.iter().map(|s| s.kind).collect();
    assert_eq!(kinds, [RowScopeKind::MergeMatch, RowScopeKind::MergeDelete]);
    assert!(scope.iter().all(|s| s.statement == 2));
    assert!(
        hop.filters
            .iter()
            .any(|f| f.effect == FilterEffect::ExcludesRows
                && f.columns
                    .contains(&ColumnRef::new("proj.staging.ledger", "closed"))),
        "{:?}",
        hop.filters
    );
    assert_no_bare_edges(&p);
}

#[test]
fn an_update_from_on_a_temporary_table_traces_through_it() {
    let text = "CREATE TEMP TABLE priced AS SELECT order_id, sku, quantity, 0 AS unit_price FROM staging.order_lines;\n\
UPDATE priced p SET unit_price = c.list_price FROM staging.catalog c WHERE p.sku = c.sku;\n\
CREATE OR REPLACE TABLE marts.order_values AS SELECT order_id, quantity * unit_price AS line_value FROM priced;\n";
    let p = joined(&[("pricing", "2026-11-20T06:00:00Z", text)]);
    let priced = script_table_key("proj", "pricing", "priced");
    let trace = p.trace_column(&ColumnRef::new("proj.marts.order_values", "line_value"));
    assert_eq!(
        models(&trace),
        ["proj.marts.order_values".to_string(), priced.clone()]
    );
    assert_eq!(trace.hops[1].statements, [1, 2]);
    assert!(trace.complete(), "{:?}", trace.unknown);
    assert_eq!(
        sources(&trace),
        [
            "proj.staging.catalog.list_price",
            "proj.staging.order_lines.quantity"
        ]
    );
    // the UPDATE's join condition reads the catalog's key
    let unit_price = p
        .explain_lineage()
        .get(&ColumnRef::new(priced.as_str(), "unit_price"))
        .expect("a record for the updated column")
        .clone();
    assert_eq!(unit_price.status, LineageStatus::Traced);
    assert!(unit_price
        .sources
        .contains(&ColumnRef::new("proj.staging.catalog", "list_price")));
    assert!(codes(&p, "job_temp_table_inlined").is_empty());
    assert_no_bare_edges(&p);
}

#[test]
fn an_update_of_a_temporary_table_from_its_own_columns_traces_through_it() {
    let text = "CREATE TEMP TABLE adjusted AS SELECT id, amount FROM staging.orders;\n\
UPDATE adjusted SET amount = amount * 2 WHERE id > 100;\n\
DELETE FROM adjusted WHERE amount IS NULL;\n\
CREATE OR REPLACE TABLE marts.adjusted AS SELECT id, amount FROM adjusted;\n";
    let p = joined(&[("adjust", "2026-11-20T06:00:00Z", text)]);
    let key = script_table_key("proj", "adjust", "adjusted");
    let trace = p.trace_column(&ColumnRef::new("proj.marts.adjusted", "amount"));
    assert_eq!(trace.hops[1].model, key);
    assert_eq!(trace.hops[1].statements, [1, 2, 3]);
    assert!(trace.complete(), "{:?}", trace.unknown);
    assert_eq!(sources(&trace), ["proj.staging.orders.amount"]);
    // the DELETE is a row filter of the temporary table
    let report = p.table_writers(&key).expect("writers");
    let scope = &report.writers[0].writer.row_scope;
    assert!(
        scope
            .iter()
            .any(|s| s.kind == RowScopeKind::Delete && s.statement == 3),
        "{scope:?}"
    );
    assert!(trace.hops[1]
        .filters
        .iter()
        .any(|f| f.effect == FilterEffect::ExcludesRows && f.condition.contains("IS NULL")));
}

#[test]
fn a_real_table_filled_by_create_merge_and_update_is_one_step() {
    let text =
        "CREATE OR REPLACE TABLE work.inventory AS SELECT sku, on_hand FROM staging.stock;\n\
MERGE work.inventory i USING staging.receipts r ON i.sku = r.sku\n\
  WHEN MATCHED THEN UPDATE SET on_hand = i.on_hand + r.quantity\n\
  WHEN NOT MATCHED THEN INSERT (sku, on_hand) VALUES (r.sku, r.quantity);\n\
UPDATE work.inventory SET on_hand = 0 WHERE on_hand < 0;\n\
CREATE OR REPLACE TABLE marts.inventory AS SELECT sku, on_hand FROM work.inventory;\n";
    let mut script = JobScript::new("stock_job", text);
    script.project = "proj".into();
    let (steps, problems) = script_steps(&script);
    assert!(problems.is_empty(), "{problems:?}");
    let inventory: Vec<&job_sql::JobStep> = steps
        .iter()
        .filter(|s| s.destination.last().map(String::as_str) == Some("inventory"))
        .filter(|s| s.destination.contains(&"work".to_string()))
        .collect();
    assert_eq!(inventory.len(), 1, "{steps:?}");
    assert_eq!(inventory[0].statements, [1, 2, 3]);
    assert_eq!(inventory[0].statement, 3);

    let p = joined(&[("stock_job", "2026-11-20T06:00:00Z", text)]);
    let report = p.table_writers("proj.work.inventory").expect("writers");
    assert_eq!(report.writers.len(), 1);
    assert!(codes(&p, "job_writers_unioned").is_empty());
    assert_eq!(p.models["proj.work.inventory"].job_statements, [1, 2, 3]);
    // the MERGE's ON condition is the writer's row scope, though the MERGE is not its last statement
    assert!(report.writers[0]
        .writer
        .row_scope
        .iter()
        .any(|s| s.kind == RowScopeKind::MergeMatch && s.statement == 2));
    let trace = p.trace_column(&ColumnRef::new("proj.marts.inventory", "on_hand"));
    assert_eq!(trace.hops[1].statements, [1, 2, 3]);
    assert!(trace.complete(), "{:?}", trace.unknown);
    assert_eq!(
        sources(&trace),
        [
            "proj.staging.receipts.quantity",
            "proj.staging.stock.on_hand"
        ]
    );
}

#[test]
fn a_temporary_table_that_cannot_be_followed_still_says_why_at_its_hop() {
    // INSERT ROW needs the target's columns by position, which are not followed
    let text = "CREATE TEMP TABLE pool AS SELECT id, amount FROM staging.orders;\n\
MERGE pool USING staging.more_orders m ON FALSE WHEN NOT MATCHED THEN INSERT ROW;\n\
CREATE OR REPLACE TABLE marts.pool AS SELECT id, amount FROM pool;\n";
    let p = joined(&[("pooled", "2026-11-20T06:00:00Z", text)]);
    let key = script_table_key("proj", "pooled", "pool");
    let trace = p.trace_column(&ColumnRef::new("proj.marts.pool", "amount"));
    assert_eq!(trace.hops[1].model, key);
    assert_eq!(trace.hops[1].statements, [1, 2]);
    assert_eq!(
        trace.unknown,
        vec![(ColumnRef::new(key, "amount"), "temporary_table".to_string())]
    );
    assert_no_bare_edges(&p);
}

const OPEN_ORDERS: &str = "CREATE TEMP PROCEDURE refresh_open()\n\
BEGIN\n\
  DELETE FROM marts.open_orders WHERE status = 'closed';\n\
  CREATE TEMP TABLE scratch AS SELECT order_id, status, amount FROM pending;\n\
  DELETE FROM scratch WHERE amount <= 0;\n\
  INSERT INTO marts.open_orders (order_id, status, amount) SELECT order_id, status, amount FROM scratch;\n\
  MERGE marts.open_orders o USING staging.cancellations c ON o.order_id = c.order_id\n\
    WHEN MATCHED THEN DELETE;\n\
END;\n\
CREATE TEMP TABLE pending AS SELECT order_id, status, amount FROM staging.orders WHERE status <> 'closed';\n\
CALL refresh_open();\n";

#[test]
fn a_procedure_reads_its_callers_temporary_table_as_a_hop_and_its_deletes_are_row_scope() {
    let p = joined(&[("open_job", "2026-11-20T06:00:00Z", OPEN_ORDERS)]);
    let call = p.models["proj.marts.open_orders"].job_statements.clone();
    assert_eq!(call.len(), 1, "the CALL builds it");
    let call = call[0];
    let pending = script_table_key("proj", "open_job", "pending");
    let scratch = script_table_key("proj", "open_job", &format!("call{call}__scratch"));

    let trace = p.trace_column(&ColumnRef::new("proj.marts.open_orders", "amount"));
    assert_eq!(
        models(&trace),
        [
            "proj.marts.open_orders".to_string(),
            scratch.clone(),
            pending.clone()
        ]
    );
    // the calling script's temporary table is its own hop, built by the caller's statement
    let caller = &trace.hops[2];
    assert_eq!(caller.lifecycle, TableLifecycle::Temporary);
    assert_eq!(caller.statements, [call - 1]);
    assert!(trace.complete(), "{:?}", trace.unknown);
    assert_eq!(sources(&trace), ["proj.staging.orders.amount"]);
    assert!(caller
        .filters
        .iter()
        .any(|f| f.condition.contains("status") && f.condition.contains("'closed'")));

    // the body's DELETE and MERGE ... THEN DELETE are the writer's row scope, at the CALL
    let report = p.table_writers("proj.marts.open_orders").expect("writers");
    assert_eq!(report.writers.len(), 1);
    let scope = &report.writers[0].writer.row_scope;
    let kinds: Vec<RowScopeKind> = scope.iter().map(|s| s.kind).collect();
    assert!(kinds.contains(&RowScopeKind::Delete), "{scope:?}");
    assert!(kinds.contains(&RowScopeKind::MergeDelete), "{scope:?}");
    assert!(scope.iter().all(|s| s.statement == call));
    let removed: Vec<&ColumnRef> = report.writers[0]
        .row_scope
        .iter()
        .filter(|f| f.effect == FilterEffect::ExcludesRows)
        .flat_map(|f| f.columns.iter())
        .collect();
    assert!(
        removed.contains(&&ColumnRef::new("proj.marts.open_orders", "status")),
        "{removed:?}"
    );
    assert!(
        removed.contains(&&ColumnRef::new("proj.staging.cancellations", "order_id")),
        "{removed:?}"
    );
    // the body's own temporary table keeps its DELETE as a row filter
    let inner = p
        .table_writers(&scratch)
        .expect("the body's temporary table");
    assert!(inner.writers[0]
        .writer
        .row_scope
        .iter()
        .any(|s| s.kind == RowScopeKind::Delete && s.statement == call));
    assert_no_bare_edges(&p);
}

const STAR: &str = "CREATE TEMP TABLE copied AS SELECT * FROM staging.orders;\n\
CREATE OR REPLACE TABLE marts.copied AS SELECT id, amount FROM copied;\n";

const ORDERS_COLUMNS: &str = "\
table_catalog,table_schema,table_name,column_name,ordinal_position,is_nullable,data_type
proj,staging,orders,id,1,NO,INT64
proj,staging,orders,amount,2,YES,NUMERIC
proj,staging,orders,status,3,YES,STRING
";

#[test]
fn a_star_temporary_table_is_a_hop_once_a_snapshot_lists_its_columns() {
    let key = script_table_key("proj", "copy", "copied");
    // without the columns it is read inside its reader, and a diagnostic says why
    let without = joined(&[("copy", "2026-11-20T06:00:00Z", STAR)]);
    let trace = without.trace_column(&ColumnRef::new("proj.marts.copied", "amount"));
    assert_eq!(models(&trace), ["proj.marts.copied".to_string()]);
    assert_eq!(sources(&trace), ["proj.staging.orders.amount"]);
    let inlined = codes(&without, "job_temp_table_inlined");
    assert_eq!(inlined.len(), 1, "{:?}", without.diagnostics);
    assert_eq!(inlined[0].model, "proj.marts.copied");
    assert!(
        inlined[0].message.contains("copied"),
        "{}",
        inlined[0].message
    );
    assert!(!is_asset_failure("job_temp_table_inlined"));
    let mut script = JobScript::new("copy", STAR);
    script.project = "proj".into();
    let (steps, _) = script_steps(&script);
    assert_eq!(steps[0].inlined_temps, ["copied"]);

    // with a warehouse schema snapshot that lists the source, it is a hop of its own
    let snapshot = parse_information_schema_columns_str(ORDERS_COLUMNS, "columns.csv").unwrap();
    let with = joined_with(
        &Pipeline::default().with_warehouse_schema(snapshot),
        &[("copy", "2026-11-20T06:00:00Z", STAR)],
    );
    let trace = with.trace_column(&ColumnRef::new("proj.marts.copied", "amount"));
    assert_eq!(
        models(&trace),
        ["proj.marts.copied".to_string(), key.clone()]
    );
    assert_eq!(trace.hops[1].lifecycle, TableLifecycle::Temporary);
    assert!(trace.complete(), "{:?}", trace.unknown);
    assert_eq!(sources(&trace), ["proj.staging.orders.amount"]);
    assert!(codes(&with, "job_temp_table_inlined").is_empty());
    // the temporary table's columns are the snapshot's
    let outputs: Vec<String> = with
        .explain_lineage()
        .keys()
        .filter(|c| c.table == key)
        .map(|c| c.column.clone())
        .collect();
    assert_eq!(outputs, ["amount", "id", "status"]);
    assert_no_bare_edges(&with);
}

#[test]
fn a_star_temporary_table_is_a_hop_when_a_loaded_script_defines_the_source() {
    let ddl =
        "CREATE TABLE IF NOT EXISTS staging.orders (id INT64, amount NUMERIC, status STRING);\n";
    let p = joined(&[
        ("ddl", "2026-11-19T06:00:00Z", ddl),
        ("copy", "2026-11-20T06:00:00Z", STAR),
    ]);
    let trace = p.trace_column(&ColumnRef::new("proj.marts.copied", "amount"));
    assert_eq!(
        models(&trace),
        [
            "proj.marts.copied".to_string(),
            script_table_key("proj", "copy", "copied")
        ]
    );
    assert_eq!(sources(&trace), ["proj.staging.orders.amount"]);
    assert!(codes(&p, "job_temp_table_inlined").is_empty());
}

#[test]
fn fills_of_a_table_the_script_did_not_create_stay_separate_writers() {
    // with no CREATE there is no table to read the fills into, so each is a writer and the
    // table's lineage is their union
    let text = "INSERT INTO work.daily (id, amount) SELECT id, amount FROM staging.web_orders;\n\
MERGE work.daily d USING staging.corrections c ON d.id = c.id WHEN MATCHED THEN UPDATE SET amount = c.amount;\n\
CREATE OR REPLACE TABLE marts.daily AS SELECT id, amount FROM work.daily;\n";
    let p = joined(&[("daily_job", "2026-11-20T06:00:00Z", text)]);
    let report = p.table_writers("proj.work.daily").expect("writers");
    let statements: Vec<usize> = report.writers.iter().map(|w| w.writer.statement).collect();
    assert_eq!(statements.len(), 2, "{statements:?}");
    assert!(statements.contains(&1) && statements.contains(&2));
    let trace = p.trace_column(&ColumnRef::new("proj.marts.daily", "amount"));
    assert!(trace.complete(), "{:?}", trace.unknown);
    assert_eq!(
        sources(&trace),
        [
            "proj.staging.corrections.amount",
            "proj.staging.web_orders.amount"
        ]
    );
}
