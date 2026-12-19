//! Every writer of a table loaded from job history: several writers per table, DML-only tables,
//! row-scope filters, and per-writer run times.

use kumosql_pipeline::job_sql::{
    normalize_timestamp, parse_job_history_str, with_jobs, JobScript, JobSet,
};
use kumosql_pipeline::*;
use serde_json::{json, Value};

fn history(rows: Value) -> JobSet {
    parse_job_history_str(&rows.to_string(), "history.json").unwrap()
}

fn destination(table: &str) -> Value {
    let parts: Vec<&str> = table.split('.').collect();
    json!({"projectId": parts[0], "datasetId": parts[1], "tableId": parts[2]})
}

fn job(id: &str, kind: &str, table: &str, query: &str, created: &str) -> Value {
    json!({
        "job_id": id,
        "creation_time": created,
        "project_id": "proj",
        "statement_type": kind,
        "destination_table": destination(table),
        "query": query,
    })
}

fn readers() -> Pipeline {
    Pipeline::from_sql([(
        "proj.mart.revenue",
        "SELECT SUM(amount) AS revenue FROM `proj.staging.orders`",
    )])
}

/// A `CREATE OR REPLACE` script and an `INSERT` backfill, both writing `proj.staging.orders`.
fn two_writers() -> Vec<Value> {
    vec![
        job(
            "build_2",
            "CREATE_TABLE_AS_SELECT",
            "proj.staging.orders",
            "CREATE OR REPLACE TABLE `proj.staging.orders` AS SELECT order_id, amount FROM `proj.raw.orders` WHERE status = 'paid'",
            "2026-11-02T06:00:00Z",
        ),
        job(
            "build_1",
            "CREATE_TABLE_AS_SELECT",
            "proj.staging.orders",
            "CREATE OR REPLACE TABLE `proj.staging.orders` AS SELECT order_id, amount FROM `proj.raw.orders` WHERE status = 'paid'",
            "2026-11-01T06:00:00Z",
        ),
        job(
            "backfill_1",
            "INSERT",
            "proj.staging.orders",
            "INSERT INTO `proj.staging.orders` (order_id, amount) SELECT id, total FROM `proj.archive.orders`",
            "2026-10-15T09:00:00Z",
        ),
    ]
}

#[test]
fn every_writer_of_a_table_is_traced_and_readers_depend_on_all_of_them() {
    let p = with_jobs(&readers(), &[history(json!(two_writers()))]);
    let report = p.table_writers("proj.staging.orders").expect("writers");
    assert_eq!((report.writers_total, report.writers_traced), (2, 2));
    assert!(report.complete());
    let kinds: Vec<(&str, &str, usize)> = report
        .writers
        .iter()
        .map(|w| {
            (
                w.writer.job_id.as_str(),
                w.writer.statement_kind.as_str(),
                w.writer.runs,
            )
        })
        .collect();
    // the CREATE defines the table and comes first; its two runs fold into one writer whose job
    // id is the latest run's
    assert_eq!(
        kinds,
        [("build_2", "create_table", 2), ("backfill_1", "insert", 1)]
    );
    let create = &report.writers[0];
    assert_eq!(
        create.writer.first_run.as_deref(),
        Some("2026-11-01T06:00:00.000000Z")
    );
    assert_eq!(
        create.writer.last_run.as_deref(),
        Some("2026-11-02T06:00:00.000000Z")
    );
    let amount = |w: &WriterLineage| -> Vec<String> {
        w.columns
            .iter()
            .find(|c| c.column.column == "amount")
            .expect("amount")
            .sources
            .iter()
            .map(|s| s.to_string())
            .collect()
    };
    assert_eq!(amount(&report.writers[0]), ["proj.raw.orders.amount"]);
    assert_eq!(amount(&report.writers[1]), ["proj.archive.orders.total"]);

    // the table's own lineage is the union of its writers'
    let union = &p.explain_lineage()[&ColumnRef::new("proj.staging.orders", "amount")];
    let sources: Vec<String> = union.sources.iter().map(|s| s.to_string()).collect();
    assert_eq!(
        sources,
        ["proj.archive.orders.total", "proj.raw.orders.amount"]
    );

    // a reader traces through both writers, each hop naming its writer
    let trace = p.trace_column(&ColumnRef::new("proj.mart.revenue", "revenue"));
    assert!(trace.complete(), "{:?}", trace.unknown);
    let branches: Vec<(Option<&str>, Vec<String>)> = trace
        .hops
        .iter()
        .filter(|h| h.model == "proj.staging.orders")
        .map(|h| {
            (
                h.job_id.as_deref(),
                h.sources.iter().map(|s| s.to_string()).collect(),
            )
        })
        .collect();
    assert_eq!(
        branches,
        [
            (Some("build_2"), vec!["proj.raw.orders.amount".to_string()]),
            (
                Some("backfill_1"),
                vec!["proj.archive.orders.total".to_string()]
            ),
        ]
    );
    let ends: Vec<String> = trace.sources.iter().map(|s| s.to_string()).collect();
    assert_eq!(
        ends,
        ["proj.archive.orders.total", "proj.raw.orders.amount"]
    );

    // several writers are reported as a union, not as a gap
    assert!(p
        .diagnostics
        .iter()
        .any(|d| d.code == "job_writers_unioned" && d.model == "proj.staging.orders"));
    assert!(!p
        .diagnostics
        .iter()
        .any(|d| d.code == "job_writer_ambiguous"));
    assert!(p.completeness().complete, "{:?}", p.completeness());

    // one row per writer and column, each stamped with the writer
    let rows = p.writer_lineage_report();
    let stamped: Vec<(&str, &str)> = rows
        .iter()
        .filter(|r| r["column"] == "amount")
        .map(|r| (r["job_id"].as_str().unwrap(), r["node"].as_str().unwrap()))
        .collect();
    assert_eq!(
        stamped,
        [
            ("build_2", "proj.staging.orders"),
            ("backfill_1", "proj.staging.orders")
        ]
    );
    assert!(rows.iter().all(|r| r["writers_total"] == 2));
}

#[test]
fn an_insert_without_columns_takes_the_columns_an_earlier_create_gives() {
    let mut rows = two_writers();
    rows[2] = job(
        "backfill_1",
        "INSERT",
        "proj.staging.orders",
        "INSERT INTO `proj.staging.orders` SELECT id, total FROM `proj.archive.orders`",
        "2026-10-15T09:00:00Z",
    );
    let p = with_jobs(&readers(), &[history(json!(rows))]);
    let report = p.table_writers("proj.staging.orders").unwrap();
    let insert = &report.writers[1];
    let names: Vec<&str> = insert
        .columns
        .iter()
        .map(|c| c.column.column.as_str())
        .collect();
    assert_eq!(names, ["order_id", "amount"]);
    let sources: Vec<String> = insert.columns[1]
        .sources
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert_eq!(sources, ["proj.archive.orders.total"]);
}

#[test]
fn an_insert_without_columns_takes_the_columns_its_script_declares() {
    let script = JobScript::new(
        "totals",
        "CREATE TABLE IF NOT EXISTS proj.staging.totals (day DATE, total INT64);\n\
         INSERT INTO proj.staging.totals SELECT DATE(created_at), SUM(x) FROM proj.raw.t GROUP BY 1;",
    );
    let set = JobSet {
        source: "inline".into(),
        scripts: vec![script],
        ..JobSet::default()
    };
    let p = with_jobs(&Pipeline::default(), &[set]);
    let total = &p.explain_lineage()[&ColumnRef::new("proj.staging.totals", "total")];
    let sources: Vec<String> = total.sources.iter().map(|s| s.to_string()).collect();
    assert_eq!(sources, ["proj.raw.t.x"]);
    assert_eq!(
        p.job_writers["proj.staging.totals"].declared_columns,
        Some(vec!["day".to_string(), "total".to_string()])
    );
}

#[test]
fn a_merge_only_table_gets_a_producer_with_its_match_and_delete_scope() {
    let rows = json!([job(
        "sync_customers",
        "MERGE",
        "proj.staging.customers",
        "MERGE `proj.staging.customers` AS t USING `proj.raw.customers` AS s ON t.id = s.id \
         WHEN MATCHED AND s.deleted THEN DELETE \
         WHEN MATCHED THEN UPDATE SET name = s.name \
         WHEN NOT MATCHED THEN INSERT (id, name) VALUES (s.id, s.name)",
        "2026-11-01T06:00:00Z",
    )]);
    let p = with_jobs(&Pipeline::default(), &[history(rows)]);
    let model = &p.models["proj.staging.customers"];
    assert_eq!(model.job_id.as_deref(), Some("sync_customers"));
    let report = p.table_writers("proj.staging.customers").unwrap();
    let writer = &report.writers[0];
    assert_eq!(writer.writer.statement_kind, "merge");
    let name = writer
        .columns
        .iter()
        .find(|c| c.column.column == "name")
        .unwrap();
    assert!(name
        .sources
        .contains(&ColumnRef::new("proj.raw.customers", "name")));
    let kinds: Vec<RowScopeKind> = writer.writer.row_scope.iter().map(|s| s.kind).collect();
    assert_eq!(kinds, [RowScopeKind::MergeMatch, RowScopeKind::MergeDelete]);
    // the delete clause removes rows: a filter on the writer and on the table's lineage
    let delete: Vec<&ColumnFilter> = writer
        .row_scope
        .iter()
        .filter(|f| f.scope.contains("merge delete"))
        .collect();
    assert!(!delete.is_empty(), "{:?}", writer.row_scope);
    assert!(delete
        .iter()
        .all(|f| f.effect == FilterEffect::ExcludesRows));
    assert!(delete.iter().any(|f| f
        .columns
        .contains(&ColumnRef::new("proj.raw.customers", "deleted"))));
    let union = &p.explain_lineage()[&ColumnRef::new("proj.staging.customers", "name")];
    assert!(union
        .filters
        .as_ref()
        .unwrap()
        .iter()
        .any(|f| f.scope.contains("merge delete") && f.effect == FilterEffect::ExcludesRows));
    let matched = writer
        .row_scope
        .iter()
        .find(|f| f.scope.contains("merge on"))
        .expect("merge on scope");
    assert_eq!(matched.effect, FilterEffect::MatchesOnly);
}

#[test]
fn delete_statements_scope_the_rows_of_the_table() {
    let rows = json!([
        {
            "job_id": "reload_events",
            "creation_time": "2026-11-01T06:00:00Z",
            "project_id": "proj",
            "statement_type": "SCRIPT",
            "query": "DELETE FROM `proj.staging.events` WHERE event_day = CURRENT_DATE();\n\
                      INSERT INTO `proj.staging.events` (event_day, n) \
                      SELECT DATE(created_at), COUNT(*) FROM `proj.raw.events` GROUP BY 1;",
        },
        job(
            "purge_events",
            "DELETE",
            "proj.staging.events",
            "DELETE FROM `proj.staging.events` WHERE event_day < '2020-01-01'",
            "2026-11-03T06:00:00Z",
        ),
    ]);
    let p = with_jobs(&Pipeline::default(), &[history(rows)]);
    let report = p.table_writers("proj.staging.events").unwrap();
    assert_eq!((report.writers_total, report.writers_traced), (2, 2));
    let insert = &report.writers[0];
    assert_eq!(
        (insert.writer.job_id.as_str(), insert.writer.step),
        ("reload_events", 1)
    );
    let purge = &report.writers[1];
    assert_eq!(
        (
            purge.writer.job_id.as_str(),
            purge.writer.step,
            purge.writer.statement_kind.as_str()
        ),
        ("purge_events", 0, "delete")
    );
    assert!(purge.columns.is_empty());
    assert_eq!(purge.row_scope.len(), 1);
    // the insert writer is scoped by its own DELETE and by the purge job's
    let scoped: Vec<&str> = insert.row_scope.iter().map(|f| f.scope.as_str()).collect();
    assert_eq!(
        scoped,
        [
            "job reload_events step 1: delete (statement 1)",
            "job purge_events step 0: delete (statement 1)"
        ]
    );
    for filter in &insert.row_scope {
        assert_eq!(filter.effect, FilterEffect::ExcludesRows);
        assert_eq!(
            filter.columns,
            [ColumnRef::new("proj.staging.events", "event_day")]
        );
    }
    let n = insert
        .columns
        .iter()
        .find(|c| c.column.column == "n")
        .unwrap();
    assert_eq!(
        n.filters
            .as_ref()
            .unwrap()
            .iter()
            .filter(|f| f.scope.contains("delete"))
            .count(),
        2
    );
    // the table's model filters carry them too
    let filters = p.model_filters("proj.staging.events").unwrap();
    assert_eq!(
        filters
            .rows
            .iter()
            .filter(|f| f.effect == FilterEffect::ExcludesRows)
            .count(),
        2
    );
}

#[test]
fn update_from_is_read_as_the_merge_it_equals() {
    let rows = json!([
        job(
            "build_accounts",
            "CREATE_TABLE_AS_SELECT",
            "proj.staging.accounts",
            "CREATE OR REPLACE TABLE `proj.staging.accounts` AS SELECT id, tier, score FROM `proj.raw.accounts`",
            "2026-11-01T06:00:00Z",
        ),
        job(
            "set_tier",
            "UPDATE",
            "proj.staging.accounts",
            "UPDATE `proj.staging.accounts` a SET tier = t.tier FROM `proj.raw.tiers` t WHERE a.id = t.account_id",
            "2026-11-01T07:00:00Z",
        ),
        job(
            "set_score",
            "UPDATE",
            "proj.staging.accounts",
            "UPDATE `proj.staging.accounts` a SET score = s.points + b.bonus \
             FROM `proj.raw.scores` s JOIN `proj.raw.bonus` b ON s.id = b.id WHERE a.id = s.id",
            "2026-11-01T08:00:00Z",
        ),
    ]);
    let p = with_jobs(&Pipeline::default(), &[history(rows)]);
    let report = p.table_writers("proj.staging.accounts").unwrap();
    assert_eq!((report.writers_total, report.writers_traced), (3, 3));
    let of = |job: &str, column: &str| -> Vec<String> {
        let writer = report
            .writers
            .iter()
            .find(|w| w.writer.job_id == job)
            .unwrap();
        assert_eq!(
            writer.writer.statement_kind,
            if job == "build_accounts" {
                "create_table"
            } else {
                "update"
            }
        );
        writer
            .columns
            .iter()
            .find(|c| c.column.column == column)
            .unwrap()
            .sources
            .iter()
            .map(|s| s.to_string())
            .collect()
    };
    assert_eq!(of("set_tier", "tier"), ["proj.raw.tiers.tier"]);
    assert_eq!(
        of("set_score", "score"),
        ["proj.raw.bonus.bonus", "proj.raw.scores.points"]
    );
    // the update writers write only the columns they set
    let set_tier = report
        .writers
        .iter()
        .find(|w| w.writer.job_id == "set_tier")
        .unwrap();
    assert_eq!(set_tier.columns.len(), 1);
    let tier = &p.explain_lineage()[&ColumnRef::new("proj.staging.accounts", "tier")];
    let sources: Vec<String> = tier.sources.iter().map(|s| s.to_string()).collect();
    assert_eq!(sources, ["proj.raw.accounts.tier", "proj.raw.tiers.tier"]);
}

#[test]
fn an_update_only_table_gets_a_producer() {
    let rows = json!([job(
        "expire_flags",
        "UPDATE",
        "proj.staging.flags",
        "UPDATE `proj.staging.flags` SET active = FALSE, note = reason WHERE expires < CURRENT_DATE()",
        "2026-11-01T06:00:00Z",
    )]);
    let p = with_jobs(&Pipeline::default(), &[history(rows)]);
    assert!(p.models.contains_key("proj.staging.flags"));
    let lineage = p.explain_lineage();
    let active = &lineage[&ColumnRef::new("proj.staging.flags", "active")];
    assert_eq!(active.status, LineageStatus::Constant);
    let note = &lineage[&ColumnRef::new("proj.staging.flags", "note")];
    assert_eq!(
        note.sources
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>(),
        ["proj.staging.flags.reason"]
    );
}

#[test]
fn end_times_are_read_in_the_forms_exports_use() {
    let cases = [
        (json!("2026-11-01T06:05:00Z"), "2026-11-01T06:05:00.000000Z"),
        (
            json!("2026-11-01 06:05:00.123 UTC"),
            "2026-11-01T06:05:00.123000Z",
        ),
        (
            json!("2026-11-01 08:05:00+02:00"),
            "2026-11-01T06:05:00.000000Z",
        ),
        (
            json!("2026-11-01 06:05:00+00"),
            "2026-11-01T06:05:00.000000Z",
        ),
        (json!("2026-11-01 06:05:00"), "2026-11-01T06:05:00.000000Z"),
        (json!("1793513100000"), "2026-11-01T06:05:00.000000Z"),
        (json!(1793513100.5), "2026-11-01T06:05:00.500000Z"),
        (json!(1793513100000000_u64), "2026-11-01T06:05:00.000000Z"),
        (json!("1.7935131E9"), "2026-11-01T06:05:00.000000Z"),
    ];
    for (value, expected) in cases {
        assert_eq!(
            normalize_timestamp(&value).as_deref(),
            Some(expected),
            "{value}"
        );
    }
    assert_eq!(normalize_timestamp(&json!(null)), None);
    assert_eq!(normalize_timestamp(&json!("")), None);
    assert_eq!(
        normalize_timestamp(&json!("last tuesday")).as_deref(),
        Some("last tuesday")
    );

    // a flattened row, an API job resource with epoch milliseconds, and CSV text
    let query = "SELECT a FROM `proj.raw.t`";
    let rows = json!([
        {"job_id": "q_1", "creation_time": "2026-11-01 06:00:00 UTC", "end_time": "2026-11-01 06:05:00 UTC",
         "statement_type": "SELECT", "destination_table": "proj.staging.t", "query": query},
        {"jobReference": {"jobId": "q_2", "projectId": "proj"},
         "configuration": {"query": {"query": query, "destinationTable": destination("proj.staging.t")}},
         "statistics": {"creationTime": "1793599200000", "startTime": "1793599201000", "endTime": "1793599500000",
                        "query": {"statementType": "SELECT"}}},
    ]);
    let set = history(rows);
    let [script] = set.scripts.as_slice() else {
        panic!("{:?}", set.scripts);
    };
    assert_eq!(script.runs, 2);
    assert_eq!(script.job_id, "q_2");
    assert_eq!(
        script.last_end_time.as_deref(),
        Some("2026-11-02T06:05:00.000000Z")
    );
    assert_eq!(
        script.last_run.as_deref(),
        Some("2026-11-02T06:00:01.000000Z")
    );
    assert_eq!(
        script.first_run.as_deref(),
        Some("2026-11-01T06:00:00.000000Z")
    );
    let csv = "job_id,creation_time,end_time,statement_type,destination_table,query\n\
               c_1,2026-11-01 06:00:00 UTC,1793513100,SELECT,proj.staging.t,\"SELECT a FROM `proj.raw.t`\"\n";
    let set = parse_job_history_str(csv, "jobs.csv").unwrap();
    assert_eq!(
        set.scripts[0].last_end_time.as_deref(),
        Some("2026-11-01T06:05:00.000000Z")
    );

    // the writer carries the latest run's job id and end time
    let p = with_jobs(
        &Pipeline::default(),
        &[history(json!([
            {"job_id": "q_1", "creation_time": "2026-11-01 06:00:00 UTC", "end_time": "2026-11-01 06:05:00 UTC",
             "statement_type": "SELECT", "destination_table": "proj.staging.t", "query": query},
            {"job_id": "q_2", "creation_time": "2026-11-02 06:00:00 UTC", "end_time": "2026-11-02 06:07:00 UTC",
             "statement_type": "SELECT", "destination_table": "proj.staging.t", "query": query},
        ]))],
    );
    let report = p.table_writers("proj.staging.t").unwrap();
    let writer = &report.writers[0].writer;
    assert_eq!(
        (
            writer.job_id.as_str(),
            writer.runs,
            writer.statement_kind.as_str()
        ),
        ("q_2", 2, "select")
    );
    assert_eq!(
        writer.last_end_time.as_deref(),
        Some("2026-11-02T06:07:00.000000Z")
    );
}

#[test]
fn failed_and_dry_run_jobs_are_not_writers() {
    let mut rows = two_writers();
    let mut failed = job(
        "broken_1",
        "INSERT",
        "proj.staging.orders",
        "INSERT INTO `proj.staging.orders` (order_id, amount) SELECT id, x FROM `proj.raw.other`",
        "2026-11-03T06:00:00Z",
    );
    failed["error_result"] = json!({"reason": "invalidQuery"});
    let mut dry = job(
        "dry_1",
        "INSERT",
        "proj.staging.orders",
        "INSERT INTO `proj.staging.orders` (order_id, amount) SELECT id, y FROM `proj.raw.dry`",
        "2026-11-03T07:00:00Z",
    );
    dry["dry_run"] = json!(true);
    rows.push(failed);
    rows.push(dry);
    let set = history(json!(rows));
    assert_eq!((set.summary["failed"], set.summary["dry_runs"]), (1, 1));
    let p = with_jobs(&readers(), &[set]);
    let report = p.table_writers("proj.staging.orders").unwrap();
    assert_eq!((report.writers_total, report.writers_traced), (2, 2));
}

#[test]
fn writers_whose_sql_cannot_be_read_are_counted_but_not_traced() {
    let mut rows = two_writers();
    // no query text: the history still says which table it wrote
    rows.push(job(
        "export_1",
        "INSERT",
        "proj.staging.orders",
        "",
        "2026-11-04T06:00:00Z",
    ));
    // a script that writes the table through a procedure that is not loaded
    rows.push(json!({
        "job_id": "nightly", "creation_time": "2026-11-04T07:00:00Z", "project_id": "proj",
        "statement_type": "SCRIPT", "query": "CALL `proj.ops.refresh_orders`();"
    }));
    rows.push(json!({
        "job_id": "nightly_1", "parent_job_id": "nightly", "creation_time": "2026-11-04T07:00:01Z",
        "project_id": "proj", "statement_type": "INSERT",
        "destination_table": destination("proj.staging.orders"), "query": ""
    }));
    let p = with_jobs(&readers(), &[history(json!(rows))]);
    let report = p.table_writers("proj.staging.orders").unwrap();
    assert_eq!((report.writers_total, report.writers_traced), (4, 2));
    assert!(!report.complete());
    let reasons: Vec<(&str, WriterGap)> = report
        .untraced
        .iter()
        .map(|u| (u.job_id.as_str(), u.reason))
        .collect();
    assert_eq!(
        reasons,
        [
            ("export_1", WriterGap::NoQueryText),
            ("nightly", WriterGap::CallNotInlined)
        ]
    );
    let gap = p
        .diagnostics
        .iter()
        .find(|d| d.code == "job_writer_untraced")
        .expect("untraced writers are a gap");
    assert!(gap.message.contains("export_1") && !gap.message.contains("INSERT"));
    // a trace through the table is a lower bound
    let trace = p.trace_column(&ColumnRef::new("proj.mart.revenue", "revenue"));
    assert!(trace
        .unknown
        .iter()
        .any(|(c, reason)| c.table == "proj.staging.orders" && reason == "job_writer_untraced"));
    assert!(!p.completeness().complete);
}

#[test]
fn a_writer_whose_statement_does_not_trace_is_counted_as_untraced() {
    let mut rows = two_writers();
    rows.push(job(
        "odd_1",
        "INSERT",
        "proj.staging.orders",
        "INSERT INTO `proj.staging.orders` (order_id, amount) SELECT id, FROM WHERE",
        "2026-11-05T06:00:00Z",
    ));
    let p = with_jobs(&readers(), &[history(json!(rows))]);
    let report = p.table_writers("proj.staging.orders").unwrap();
    assert_eq!(report.writers_total, 3);
    assert_eq!(report.writers_traced, 2);
    assert_eq!(report.untraced.len(), 1);
    assert_eq!(report.untraced[0].job_id, "odd_1");
}

#[test]
fn the_project_model_is_kept_and_its_job_writers_are_reported() {
    let project = Pipeline::from_sql([(
        "proj.staging.orders",
        "SELECT order_id, amount FROM `proj.raw.orders`",
    )]);
    let p = with_jobs(&project, &[history(json!(two_writers()))]);
    assert_eq!(p.models["proj.staging.orders"].job_id, None);
    let report = p.table_writers("proj.staging.orders").unwrap();
    assert_eq!(report.kept_model.as_deref(), Some("proj.staging.orders"));
    assert_eq!((report.writers_total, report.writers_traced), (3, 1));
    assert!(report
        .untraced
        .iter()
        .all(|u| u.reason == WriterGap::ProjectModel));
    assert!(p
        .diagnostics
        .iter()
        .any(|d| d.code == "job_writer_ambiguous" && d.model == "proj.staging.orders"));
    // keeping the project's model is not a gap in its lineage
    let trace = p.trace_column(&ColumnRef::new("proj.staging.orders", "amount"));
    assert!(trace.complete(), "{:?}", trace.unknown);
}
