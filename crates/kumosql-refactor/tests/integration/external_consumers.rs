//! Readers outside the project in a change report: which consumers a change reaches, by column
//! where the export names columns, and the readers of tables nobody defines.

use kumosql_pipeline::{Model, ModelKind, Pipeline, SourceSchema, Target};
use kumosql_refactor::change_report::{build_change_report, ReportOptions};
use kumosql_refactor::consumer_usage::{parse, ConsumerUsage};
use serde_json::{json, Value};

fn schema(columns: &[&str]) -> SourceSchema {
    let mut schema = SourceSchema::new();
    schema.insert(
        "p.raw.orders".into(),
        columns
            .iter()
            .map(|c| (c.to_string(), "STRING".to_string()))
            .collect(),
    );
    schema
}

fn snapshot(models: Vec<(&str, ModelKind, &str)>, columns: &[&str]) -> Pipeline {
    Pipeline::new(
        models.into_iter().map(|(name, kind, sql)| {
            Model::new(Target::new("p", "d", name), kind, sql)
                .with_path(format!("definitions/{name}.sqlx"))
        }),
        vec![Target::new("p", "raw", "orders")],
        schema(columns),
    )
}

fn usage(csv: &str) -> ConsumerUsage {
    parse(csv).unwrap().expect("a consumer export")
}

fn report(base: &Pipeline, head: &Pipeline, usage: &ConsumerUsage) -> Value {
    build_change_report(
        base,
        head,
        &ReportOptions {
            skip_overlaps: true,
            usage: Some(usage),
            ..ReportOptions::default()
        },
    )
}

fn change<'a>(report: &'a Value, model: &str) -> &'a Value {
    report["changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["model"] == model)
        .unwrap_or_else(|| panic!("{model}: {report}"))
}

fn names(change: &Value) -> Vec<String> {
    change["external_consumers"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|e| {
                    format!(
                        "{}:{}",
                        e["consumer"].as_str().unwrap(),
                        e["reason"].as_str().unwrap()
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

const EXPORT: &str = "consumer,consumer_type,table,columns,last_seen,frequency\n\
Sales board,bi_workbook,d.s,id,2026-11-02,14\n\
Extra board,dashboard,d.s,extra,2026-11-03,3\n\
Star reader,warehouse_reader,p.d.s,*,2026-11-04,9\n\
Blind job,scheduled_job,D.S,,2026-11-05,30\n\
Other board,dashboard,d.other,id,2026-11-05,1\n\
Old board,bi_workbook,legacy.gone,id,2026-10-01,2\n";

#[test]
fn a_moved_contract_reaches_readers_of_the_changed_columns_and_unknown_readers() {
    // `extra` leaves the output: only readers of it, of `*` or of unknown columns are reached
    let base = snapshot(
        vec![
            ("s", ModelKind::View, "SELECT * FROM `p.raw.orders`"),
            ("down", ModelKind::Table, "SELECT id FROM `p.d.s`"),
            ("other", ModelKind::Table, "SELECT 1 AS id"),
        ],
        &["id", "extra"],
    );
    let head = snapshot(
        vec![
            ("s", ModelKind::View, "SELECT * FROM `p.raw.orders`"),
            ("down", ModelKind::Table, "SELECT id FROM `p.d.s`"),
            ("other", ModelKind::Table, "SELECT 1 AS id"),
        ],
        &["id"],
    );
    let report = report(&base, &head, &usage(EXPORT));
    let s = change(&report, "d.s");
    assert_eq!(s["contract"]["columns_removed"], json!(["extra"]), "{s}");
    let reached = names(s);
    // Sales board reads only `id`: not reached. The others read `extra`, `*` or unknown.
    assert_eq!(
        reached,
        [
            "Extra board:columns_changed",
            "Blind job:columns_changed",
            "Star reader:columns_changed",
        ],
        "{s}"
    );
    let extra = &s["external_consumers"][0];
    assert_eq!(extra["type"], "dashboard");
    assert_eq!(extra["columns"], json!(["extra"]));
    assert_eq!(extra["affected_columns"], json!(["extra"]));
    assert_eq!(extra["columns_known"], json!(true));
    assert_eq!(extra["frequency"], json!(3));
    let blind = &s["external_consumers"][1];
    assert_eq!(blind["columns_known"], json!(false));
    assert!(blind.get("columns").is_none());
    // the reader of an unrelated model is not listed anywhere, and the unknown table is reported
    assert!(report["changes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c["model"] != "d.other"));
    let unmatched = report["unmatched_external_consumers"].as_array().unwrap();
    assert_eq!(unmatched.len(), 1, "{report}");
    assert_eq!(unmatched[0]["consumer"], "Old board");
    assert_eq!(unmatched[0]["table"], "legacy.gone");
    assert_eq!(unmatched[0]["reason"], "table_not_in_project");
}

#[test]
fn a_removed_model_reaches_every_reader_and_a_changed_query_everyone_downstream() {
    let base = snapshot(
        vec![
            ("gone", ModelKind::Table, "SELECT id FROM `p.raw.orders`"),
            (
                "s",
                ModelKind::Table,
                "SELECT id FROM `p.raw.orders` WHERE id > 1",
            ),
            ("down", ModelKind::Table, "SELECT id FROM `p.d.s`"),
        ],
        &["id"],
    );
    let head = snapshot(
        vec![
            (
                "s",
                ModelKind::Table,
                "SELECT id FROM `p.raw.orders` WHERE id > 5",
            ),
            ("down", ModelKind::Table, "SELECT id FROM `p.d.s`"),
        ],
        &["id"],
    );
    let export = usage(
        "consumer,consumer_type,table,columns\n\
         A,bi_workbook,d.gone,id\n\
         B,scheduled_job,d.gone,\n\
         C,dashboard,d.s,id\n\
         D,dashboard,d.down,id\n",
    );
    let report = report(&base, &head, &export);
    assert_eq!(
        names(change(&report, "d.gone")),
        ["A:table_removed", "B:table_removed"]
    );
    let s = change(&report, "d.s");
    assert_eq!(
        names(s),
        ["C:query_changed", "D:downstream_of_change"],
        "{s}"
    );
    assert!(report.get("unmatched_external_consumers").is_none());
}

#[test]
fn a_proven_rewrite_reaches_nobody() {
    let base = snapshot(
        vec![(
            "s",
            ModelKind::View,
            "SELECT id FROM `p.raw.orders` WHERE 1 = 1",
        )],
        &["id"],
    );
    let head = snapshot(
        vec![("s", ModelKind::View, "SELECT id FROM `p.raw.orders`")],
        &["id"],
    );
    let report = report(&base, &head, &usage("consumer,table,columns\nA,d.s,id\n"));
    let s = change(&report, "d.s");
    assert_eq!(s["verification"]["label"], json!("proven"), "{s}");
    assert!(s.get("external_consumers").is_none(), "{s}");
}

#[test]
fn without_usage_the_report_is_unchanged() {
    let base = snapshot(
        vec![("gone", ModelKind::Table, "SELECT id FROM `p.raw.orders`")],
        &["id"],
    );
    let head = snapshot(vec![], &["id"]);
    let report = build_change_report(
        &base,
        &head,
        &ReportOptions {
            skip_overlaps: true,
            ..ReportOptions::default()
        },
    );
    assert!(change(&report, "d.gone")
        .get("external_consumers")
        .is_none());
    assert!(report.get("unmatched_external_consumers").is_none());
}
