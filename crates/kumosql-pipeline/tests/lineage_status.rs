//! Gap reasons, table statuses and caller roots over pipelines built from scheduled-job history
//! and a Dataform project (see `kumosql_pipeline::lineage_status`).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use kumosql_pipeline::job_sql::{load_job_sql, parse_job_history_str, with_jobs};
use kumosql_pipeline::*;

/// Job history as BigQuery's `INFORMATION_SCHEMA.JOBS` exports it, one job per line.
const HISTORY: &str = r#"{"job_id": "orders_job", "creation_time": "2026-11-01T06:00:00Z", "project_id": "proj", "statement_type": "CREATE_TABLE_AS_SELECT", "query": "CREATE OR REPLACE TABLE proj.staging.orders AS SELECT o.order_id, o.amount, c.region FROM `proj.raw.orders` o JOIN proj.staging.customers c USING (customer_id) WHERE o.amount > 0", "destination_table": {"project_id": "proj", "dataset_id": "staging", "table_id": "orders"}}
{"job_id": "revenue_job", "creation_time": "2026-11-01T07:00:00Z", "project_id": "proj", "statement_type": "SELECT", "query": "SELECT region, SUM(amount) AS revenue, COUNT(order_id) AS orders FROM proj.staging.orders GROUP BY region", "destination_table": {"project_id": "proj", "dataset_id": "marts", "table_id": "revenue"}}
{"job_id": "events_job", "creation_time": "2026-11-01T07:00:00Z", "project_id": "proj", "statement_type": "SELECT", "query": "SELECT * FROM proj.raw.events", "destination_table": {"project_id": "proj", "dataset_id": "staging", "table_id": "events"}}
{"job_id": "joined_job", "creation_time": "2026-11-01T07:00:00Z", "project_id": "proj", "statement_type": "SELECT", "query": "SELECT id, a.k FROM proj.raw.left_side a JOIN proj.raw.right_side b ON a.k = b.k", "destination_table": {"project_id": "proj", "dataset_id": "staging", "table_id": "joined"}}
{"job_id": "view_job", "creation_time": "2026-11-01T08:00:00Z", "project_id": "proj", "statement_type": "SELECT", "query": "SELECT v.k FROM proj.reporting.summary_view v", "destination_table": {"project_id": "proj", "dataset_id": "marts", "table_id": "from_view"}}"#;

fn history() -> Pipeline {
    let mut p = with_jobs(
        &Pipeline::default(),
        &[parse_job_history_str(HISTORY, "history.jsonl").unwrap()],
    );
    // a view whose definition is not loaded
    p.table_types
        .insert("proj.reporting.summary_view".into(), "VIEW".into());
    p.invalidate();
    p
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/job_lineage")
}

/// A Dataform project with declarations, joined with the scheduled jobs that build some of them.
fn project_with_jobs() -> Pipeline {
    let project = load_sqlx_project(&fixture().join("dataform"), None).unwrap();
    with_jobs(&project, &[load_job_sql(fixture().join("jobs")).unwrap()])
}

fn kinds(trace: &ColumnTrace) -> Vec<IncompleteKind> {
    trace.incompleteness().into_iter().map(|g| g.kind).collect()
}

#[test]
fn every_existing_reason_code_has_a_kind() {
    use IncompleteKind::*;
    let cases: &[(&str, IncompleteKind)] = &[
        ("filters_unknown", FiltersUnknown),
        ("unexpanded_star", UnexpandedStar),
        ("unknown_column", UnknownColumn),
        ("not_written", UnknownColumn),
        ("unresolved_column", Unresolved),
        ("ambiguous_column", Unresolved),
        ("ambiguous_reference", Unresolved),
        ("untraceable_source", Unresolved),
        ("qualify_error", Unresolved),
        ("nested_field", Unresolved),
        ("nested_field: payload.x", Unresolved),
        ("unnest_element", Unresolved),
        ("pattern_variable_shadows_column", Unresolved),
        ("unknown_reads", Unresolved),
        ("insert_target_columns", InsertColumnsUnknown),
        ("temporary_table", TemporaryTable),
        ("opaque_view", OpaqueView),
        ("unparsed_model", UnparsedModel),
        ("unparsed", UnparsedModel),
        ("parse_error", UnparsedModel),
        ("unparsed_operation", UnparsedModel),
        ("no_query", UnparsedModel),
        ("skipped_statements", UnparsedModel),
        ("lineage_error", UnparsedModel),
        ("job_sql_unread", UnparsedModel),
        ("job_call_not_inlined", CallNotInlined),
        ("dynamic SQL text", DynamicSql),
        ("unresolved_template", Template),
        ("template_columns", Template),
        ("masked_expression", Template),
        ("table_function", UnsupportedSql),
        ("recursive_cte", UnsupportedSql),
        ("too_deep", UnsupportedSql),
        ("pipe_operator", UnsupportedSql),
        ("match_recognize", UnsupportedSql),
        ("match_recognize_partition", UnsupportedSql),
        ("udf_not_modeled", UnsupportedSql),
        ("unsupported_source", UnsupportedSql),
        ("set_operation_width", UnsupportedSql),
        ("by_name_set_operation", UnsupportedSql),
        ("lineage_skipped", TimeLimit),
        ("job_writer_missing", NoProducer),
        ("no_producer", NoProducer),
        ("job_writer_ambiguous", MultipleWriters),
        ("cycle", Cycle),
        // codes other parts of the lineage work report
        ("source_table_missing", SourceMissing),
        ("dropped", Dropped),
        ("dropped_in_script", Dropped),
        ("multiple_writers", MultipleWriters),
        ("job_writer_untraced", WritersUntraced),
        ("no_query_text", WritersUntraced),
        ("not_found_in_sql", WritersUntraced),
        ("not_traced", WritersUntraced),
        ("sql_unread", UnparsedModel),
        ("insert_column_count_mismatch", InsertColumnsUnknown),
        ("job_destination_ambiguous", Unresolved),
        ("view_definition_unreadable", OpaqueView),
        // notes that are not gaps stay `other`
        ("job_writers_unioned", Other("job_writers_unioned".into())),
        ("job_sql_loaded", Other("job_sql_loaded".into())),
    ];
    for (reason, kind) in cases {
        assert_eq!(&IncompleteKind::from_reason(reason), kind, "{reason}");
    }
    // a code from the future is still sorted, and never panics
    assert_eq!(
        IncompleteKind::from_reason("intermediate_dropped_before_read"),
        Dropped
    );
    assert_eq!(
        IncompleteKind::from_reason("brand_new_reason"),
        Other("brand_new_reason".into())
    );
    // every kind's own code names it
    for kind in IncompleteKind::all() {
        assert_eq!(&IncompleteKind::from_reason(kind.code()), kind);
    }
}

#[test]
fn a_star_over_unknown_columns_is_an_unexpanded_star_gap() {
    let p = history();
    let trace = p.trace_column(&ColumnRef::new("proj.staging.events", "event_id"));
    assert!(!trace.complete());
    let gaps = trace.incompleteness();
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert_eq!(gaps[0].kind, IncompleteKind::UnexpandedStar);
    assert_eq!(gaps[0].reason, "unexpanded_star");
    assert_eq!(
        gaps[0].at,
        ColumnRef::new("proj.staging.events", "event_id")
    );
    assert_eq!(gaps[0].model, "proj.staging.events");
    assert_eq!(gaps[0].job_id.as_deref(), Some("events_job"));
}

#[test]
fn an_unqualified_column_over_two_unknown_tables_is_unresolved() {
    let p = history();
    let trace = p.trace_column(&ColumnRef::new("proj.staging.joined", "id"));
    assert!(!trace.complete());
    assert_eq!(kinds(&trace), [IncompleteKind::Unresolved]);
    // the qualified column of the same job is fine
    let fine = p.trace_column(&ColumnRef::new("proj.staging.joined", "k"));
    assert!(fine.complete(), "{:?}", fine.unknown);
}

#[test]
fn a_view_with_no_definition_is_an_opaque_view_gap() {
    let p = history();
    let trace = p.trace_column(&ColumnRef::new("proj.marts.from_view", "k"));
    assert_eq!(kinds(&trace), [IncompleteKind::OpaqueView]);
}

#[test]
fn a_temporary_table_with_no_query_is_a_temporary_table_gap() {
    let p = Pipeline::from_sql(
        "CREATE TEMP TABLE pending (order_id INT64);\n\
         CREATE OR REPLACE TABLE proj.marts.pending_orders AS SELECT order_id FROM pending;",
    );
    let key = p
        .models
        .keys()
        .find(|k| k.ends_with("pending_orders"))
        .cloned()
        .expect("model");
    let trace = p.trace_column(&ColumnRef::new(key, "order_id"));
    assert_eq!(kinds(&trace), [IncompleteKind::TemporaryTable], "{trace:?}");
    assert_eq!(trace.incompleteness()[0].reason, "temporary_table");
}

#[test]
fn unknown_filters_are_a_gap_of_their_own() {
    // lineage supplied by hand, with no row filters worked out
    let record = ColumnLineage::new(
        ColumnRef::new("proj.staging.accounts", "account_id"),
        BTreeSet::from([ColumnRef::new("proj.raw.accounts", "id")]),
        LineageStatus::Traced,
        Transform::Rename,
        None,
        None,
    );
    let p = Pipeline::default().with_manual_lineage("proj.staging.accounts", vec![record]);
    let trace = p.trace_column(&ColumnRef::new("proj.staging.accounts", "account_id"));
    // the values are traced, so the trace is complete; the filters are still a gap
    assert!(trace.complete());
    let gaps = trace.incompleteness();
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert_eq!(gaps[0].kind, IncompleteKind::FiltersUnknown);
    assert_eq!(gaps[0].model, "proj.staging.accounts");
    assert_eq!(gaps[0].at.column, "account_id");

    let json = trace.to_json();
    assert_eq!(json["complete"], true);
    assert_eq!(json["kinds"], serde_json::json!(["filters_unknown"]));
    assert_eq!(json["reasons"], serde_json::json!(["filters_unknown"]));
}

#[test]
fn trace_json_and_report_rows_carry_kinds_and_reasons() {
    let p = history();
    let json = p
        .trace_column(&ColumnRef::new("proj.staging.events", "event_id"))
        .to_json();
    assert_eq!(json["complete"], false);
    assert_eq!(json["kinds"], serde_json::json!(["unexpanded_star"]));
    assert_eq!(json["reasons"], serde_json::json!(["unexpanded_star"]));
    assert_eq!(json["gaps"][0]["kind"], "unexpanded_star");
    assert_eq!(json["gaps"][0]["node"], "proj.staging.events");
    assert!(
        json.get("ends").is_none(),
        "trace_column does not classify ends"
    );

    let rows = p.lineage_report();
    let row = |node: &str, column: &str| {
        rows.iter()
            .find(|r| r["node"] == node && r["column"] == column)
            .unwrap_or_else(|| panic!("{node}.{column}"))
            .clone()
    };
    let revenue = row("proj.marts.revenue", "revenue");
    assert_eq!(revenue["complete"], true);
    assert_eq!(revenue["kinds"], serde_json::json!([]));
    assert_eq!(revenue["reasons"], serde_json::json!([]));
    let star = row("proj.staging.events", "*");
    assert_eq!(star["complete"], false);
    assert_eq!(star["kinds"], serde_json::json!(["unexpanded_star"]));
    assert_eq!(
        row("proj.staging.joined", "id")["kinds"],
        serde_json::json!(["unresolved"])
    );
    assert!(rows
        .iter()
        .all(|r| r["kinds"].is_array() && r["reasons"].is_array()));
}

#[test]
fn a_trace_that_reaches_a_root_is_complete() {
    let p = history();
    let column = ColumnRef::new("proj.marts.revenue", "revenue");
    let roots = RootSet::from_patterns(["proj.raw.*"]);
    let trace = p.trace_column_with(&column, &TraceOptions::new().with_roots(roots));
    assert!(trace.complete(), "{:?}", trace.incompleteness());
    assert_eq!(
        trace.ends,
        [(ColumnRef::new("proj.raw.orders", "amount"), SourceEnd::Root)]
    );
    assert_eq!(
        trace.roots_reached(),
        BTreeSet::from(["proj.raw.orders".to_string()])
    );
    // the plain trace is unchanged: same sources, no classified ends
    let plain = p.trace_column(&column);
    assert_eq!(plain.sources, trace.sources);
    assert!(plain.ends.is_empty() && plain.complete());

    let json = trace.to_json();
    assert_eq!(json["ends"][0]["end"], "root");
    assert_eq!(
        json["roots_reached"],
        serde_json::json!(["proj.raw.orders"])
    );
}

#[test]
fn an_end_nothing_loaded_writes_is_a_no_producer_gap() {
    let p = history();
    let column = ColumnRef::new("proj.staging.orders", "region");
    // with no roots, a table no loaded job writes is a gap
    let trace = p.trace_column_with(&column, &TraceOptions::new());
    assert!(!trace.complete());
    let gaps = trace.incompleteness();
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert_eq!(gaps[0].kind, IncompleteKind::NoProducer);
    assert_eq!(gaps[0].reason, "no_producer");
    assert_eq!(
        gaps[0].at,
        ColumnRef::new("proj.staging.customers", "region")
    );
    // naming the table as a root (exactly) closes the gap
    let roots = RootSet::new().with("proj.staging.customers");
    let rooted = p.trace_column_with(&column, &TraceOptions::new().with_roots(roots));
    assert!(rooted.complete(), "{:?}", rooted.incompleteness());

    let rows = p.lineage_report_with(&TraceOptions::new());
    let row = rows
        .iter()
        .find(|r| r["node"] == "proj.staging.orders" && r["column"] == "region")
        .unwrap();
    assert_eq!(row["complete"], false);
    assert_eq!(row["kinds"], serde_json::json!(["no_producer"]));
    let rows = p.lineage_report_with(&TraceOptions::new().with_roots(RootSet::from_patterns([
        "proj.raw.*",
        "proj.staging.customers",
    ])));
    let row = rows
        .iter()
        .find(|r| r["node"] == "proj.marts.revenue" && r["column"] == "revenue")
        .unwrap();
    assert_eq!(row["complete"], true);
    assert_eq!(row["roots_reached"], serde_json::json!(["proj.raw.orders"]));
}

#[test]
fn a_root_stops_the_trace_even_where_a_model_or_a_gap_is() {
    let p = history();
    // the opaque view is a root: the trace ends there instead of at an unknown
    let roots = RootSet::from_patterns(["proj.reporting.*"]);
    let trace = p.trace_column_with(
        &ColumnRef::new("proj.marts.from_view", "k"),
        &TraceOptions::new().with_roots(roots),
    );
    assert!(trace.complete(), "{:?}", trace.incompleteness());
    assert!(trace.unknown.is_empty());
    assert_eq!(
        trace.roots_reached(),
        BTreeSet::from(["proj.reporting.summary_view".to_string()])
    );
    // a produced table named as a root ends the trace at its own columns
    let roots = RootSet::from_patterns(["proj.staging.orders"]);
    let trace = p.trace_column_with(
        &ColumnRef::new("proj.marts.revenue", "revenue"),
        &TraceOptions::new().with_roots(roots),
    );
    assert!(trace.complete());
    assert_eq!(trace.hops.len(), 1);
    assert_eq!(
        trace.sources,
        BTreeSet::from([ColumnRef::new("proj.staging.orders", "amount")])
    );
}

#[test]
fn every_referenced_table_has_a_status() {
    let p = history();
    let roots = RootSet::from_patterns(["proj.raw.orders", "proj.raw.left_*"]);
    let statuses = p.table_statuses(&roots);
    let kind = |t: &str| statuses.get(t).map(|s| s.kind);

    // written by a loaded job: produced, with the job
    let orders = &statuses["proj.staging.orders"];
    assert_eq!(orders.kind, TableStatusKind::Produced);
    assert_eq!(orders.writers.len(), 1, "{:?}", orders.writers);
    let writer = &orders.writers[0];
    assert_eq!(writer.model, "proj.staging.orders");
    assert_eq!(writer.job_id.as_deref(), Some("orders_job"));
    assert_eq!(writer.step, Some(1));
    assert!(writer.traced && writer.gap.is_none());
    assert!(orders.has_writer());
    assert_eq!(
        orders.readers,
        BTreeSet::from(["proj.marts.revenue".to_string()])
    );
    // roots, by exact name and by pattern
    assert_eq!(kind("proj.raw.orders"), Some(TableStatusKind::Root));
    assert!(statuses["proj.raw.orders"].root);
    assert_eq!(kind("proj.raw.left_side"), Some(TableStatusKind::Root));
    // read but written by nothing loaded, and not a root
    let customers = &statuses["proj.staging.customers"];
    assert_eq!(customers.kind, TableStatusKind::NoWriterInWindow);
    assert!(!customers.has_writer());
    assert_eq!(
        customers.readers,
        BTreeSet::from(["proj.staging.orders".to_string()])
    );
    assert_eq!(
        kind("proj.raw.events"),
        Some(TableStatusKind::NoWriterInWindow)
    );
    assert_eq!(
        kind("proj.raw.right_side"),
        Some(TableStatusKind::NoWriterInWindow)
    );
    assert_eq!(
        kind("proj.reporting.summary_view"),
        Some(TableStatusKind::OpaqueView)
    );
    // every table a model reads or writes is there
    for (model, read) in p.table_reads() {
        assert!(statuses.contains_key(&model), "{model}");
        for table in read {
            assert!(statuses.contains_key(&table), "{table}");
        }
    }
    let row = statuses["proj.staging.customers"].to_json("proj.staging.customers");
    assert_eq!(row["status"], "no_writer_in_window");
    assert_eq!(row["readers"], serde_json::json!(["proj.staging.orders"]));
}

#[test]
fn declarations_and_job_gaps_set_the_status_of_a_project_table() {
    let p = project_with_jobs();
    let statuses = p.table_statuses(&RootSet::new());
    let kind = |t: &str| statuses.get(t).map(|s| s.kind);
    // a declaration no job writes and no job dataset covers
    assert_eq!(
        kind("shop-legacy.raw.orders"),
        Some(TableStatusKind::Declared)
    );
    assert!(statuses["shop-legacy.raw.orders"].declared);
    // declared, but in a dataset the loaded jobs write, and none of them writes it
    let weekly = &statuses["shop-legacy.sandbox.returns_weekly"];
    assert_eq!(weekly.kind, TableStatusKind::NoWriterInWindow);
    assert_eq!(weekly.notes, ["job_writer_missing"]);
    // two loaded jobs write it: both are traced writers
    let totals = &statuses["shop-legacy.sandbox.customer_totals"];
    assert_eq!(totals.kind, TableStatusKind::Produced);
    let jobs: BTreeSet<&str> = totals
        .writers
        .iter()
        .filter(|w| w.traced)
        .filter_map(|w| w.job_id.as_deref())
        .collect();
    assert_eq!(
        jobs,
        BTreeSet::from(["customer_totals", "customer_totals_backfill"])
    );
    // a declaration a loaded job writes is produced by that job
    let daily = &statuses["shop-legacy.sandbox.orders_daily"];
    assert_eq!(daily.kind, TableStatusKind::Produced);
    assert_eq!(daily.writers[0].job_id.as_deref(), Some("daily_orders"));
    // a Dataform model is produced, with no job
    let marts = &statuses["shop-analytics.marts.daily_revenue"];
    assert_eq!(marts.kind, TableStatusKind::Produced);
    assert_eq!(marts.writers[0].job_id, None);

    // a trace ending at the declaration is complete with no roots at all
    let trace = p.trace_column_with(
        &ColumnRef::new("shop-analytics.marts.daily_revenue", "daily_revenue"),
        &TraceOptions::new(),
    );
    assert!(trace.complete(), "{:?}", trace.incompleteness());
    assert!(trace
        .ends
        .iter()
        .all(|(_, end)| *end == SourceEnd::Declared));
}

#[test]
fn a_table_the_schema_snapshot_does_not_list_is_missing() {
    let snapshot = kumosql_pipeline::warehouse_schema::parse_information_schema_columns_str(
        r#"[{"table_catalog": "proj", "table_schema": "raw", "table_name": "orders",
             "column_name": "amount", "ordinal_position": 1}]"#,
        "columns.json",
    )
    .unwrap();
    let history = r#"{"job_id": "gone_job", "creation_time": "2026-11-01T06:00:00Z", "project_id": "proj", "statement_type": "SELECT", "query": "SELECT g.amount FROM proj.raw.retired g", "destination_table": {"project_id": "proj", "dataset_id": "staging", "table_id": "from_retired"}}"#;
    let p = with_jobs(
        &Pipeline::default(),
        &[parse_job_history_str(history, "history.jsonl").unwrap()],
    )
    .with_warehouse_schema(snapshot);
    let statuses = p.table_statuses(&RootSet::new());
    let retired = &statuses["proj.raw.retired"];
    assert_eq!(retired.kind, TableStatusKind::Missing, "{retired:?}");
    assert_eq!(retired.notes, ["source_table_missing"]);
    let trace = p.trace_column(&ColumnRef::new("proj.staging.from_retired", "amount"));
    assert_eq!(kinds(&trace), [IncompleteKind::SourceMissing]);
}

#[test]
fn a_table_whose_only_writer_has_no_query_text_has_untraced_writers() {
    let history = format!(
        "{HISTORY}\n{}\n{}",
        r#"{"job_id": "legacy_job", "creation_time": "2026-11-01T05:00:00Z", "project_id": "proj", "statement_type": "SELECT", "destination_table": {"project_id": "proj", "dataset_id": "staging", "table_id": "legacy"}}"#,
        r#"{"job_id": "legacy_reader", "creation_time": "2026-11-01T09:00:00Z", "project_id": "proj", "statement_type": "SELECT", "query": "SELECT l.x FROM proj.staging.legacy l", "destination_table": {"project_id": "proj", "dataset_id": "marts", "table_id": "from_legacy"}}"#,
    );
    let p = with_jobs(
        &Pipeline::default(),
        &[parse_job_history_str(&history, "history.jsonl").unwrap()],
    );
    let statuses = p.table_statuses(&RootSet::new());
    let legacy = &statuses["proj.staging.legacy"];
    assert_eq!(legacy.kind, TableStatusKind::WritersUntraced, "{legacy:?}");
    assert!(!legacy.has_writer());
    assert_eq!(legacy.writers.len(), 1, "{:?}", legacy.writers);
    assert_eq!(legacy.writers[0].job_id.as_deref(), Some("legacy_job"));
    assert_eq!(legacy.writers[0].gap.as_deref(), Some("no_query_text"));

    let trace = p.trace_column_with(
        &ColumnRef::new("proj.marts.from_legacy", "x"),
        &TraceOptions::new(),
    );
    assert!(!trace.complete());
    assert_eq!(kinds(&trace), [IncompleteKind::WritersUntraced]);
}

/// One `SCRIPT` job row of a job-history export.
fn script_job(job_id: &str, text: &str) -> String {
    serde_json::json!({
        "job_id": job_id,
        "creation_time": "2026-11-20T06:00:00Z",
        "project_id": "proj",
        "statement_type": "SCRIPT",
        "query": text,
    })
    .to_string()
}

#[test]
fn tables_a_script_drops_or_keeps_temporary_have_their_own_status() {
    let builder = "CREATE TEMP TABLE recent AS SELECT id, amount FROM staging.orders;\n\
CREATE TABLE work.order_scratch AS SELECT id, amount FROM recent;\n\
CREATE OR REPLACE TABLE marts.orders AS SELECT id, amount FROM work.order_scratch;\n\
DROP TABLE work.order_scratch;\n";
    let p = with_jobs(
        &Pipeline::default(),
        &[parse_job_history_str(&script_job("builder", builder), "history.jsonl").unwrap()],
    );
    let statuses = p.table_statuses(&RootSet::new());
    let scratch = &statuses["proj.work.order_scratch"];
    assert_eq!(scratch.kind, TableStatusKind::Dropped, "{scratch:?}");
    assert_eq!(scratch.notes, ["dropped"]);
    assert!(scratch.has_writer());
    let temporary: Vec<&String> = statuses
        .iter()
        .filter(|(_, s)| s.kind == TableStatusKind::Temporary)
        .map(|(k, _)| k)
        .collect();
    assert_eq!(temporary.len(), 1, "{statuses:?}");
    assert_eq!(
        statuses["proj.marts.orders"].kind,
        TableStatusKind::Produced
    );
    // the dropped and temporary tables keep their lineage: the trace runs through them
    let trace = p.trace_column_with(
        &ColumnRef::new("proj.marts.orders", "amount"),
        &TraceOptions::new().with_roots(RootSet::from_patterns(["proj.staging.*"])),
    );
    assert!(trace.complete(), "{:?}", trace.incompleteness());
    assert_eq!(
        trace.roots_reached(),
        BTreeSet::from(["proj.staging.orders".to_string()])
    );
}
