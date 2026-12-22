//! `consolidate_tables` on a par with `reduce`: execution admission (`admit_execution`),
//! standalone assertions that are not blocking readers, the inline assertions of folded tables
//! (listed as dropped, or settled with `migrate_assertions`) and the usage-export guard.
//! Synthetic projects, offline.

use std::collections::BTreeMap;

use kumosql_pipeline::{load_from_files, Model, ModelKind, Pipeline, SourceSchema, Target};
use kumosql_prover::admission::{AdmissionCode, AdmissionPolicy};
use kumosql_prover::volatile::STABLE_QUERY_ASSUMPTION;
use kumosql_refactor::consolidate::{consolidate_tables, ConsolidateOptions, ConsolidationResult};
use kumosql_refactor::pipeline_equivalence::STABLE_QUERY_REFUSAL;
use kumosql_refactor::project_reduction::keep_set::UsageRef;

fn orders_schema() -> SourceSchema {
    let mut schema = SourceSchema::new();
    let mut columns = indexmap::IndexMap::new();
    for (c, t) in [("id", "INT64"), ("amount", "INT64"), ("status", "STRING")] {
        columns.insert(c.to_string(), t.to_string());
    }
    schema.insert("p.raw.orders".into(), columns);
    schema
}

fn model(name: &str, kind: ModelKind, sql: &str) -> Model {
    Model::new(Target::new("p", "d", name), kind, sql)
}

fn pipeline(models: Vec<Model>) -> Pipeline {
    Pipeline::new(
        models,
        vec![Target::new("p", "raw", "orders")],
        orders_schema(),
    )
}

/// Runtime errors out of scope, so only the premise under test decides.
fn scoped() -> ConsolidateOptions {
    ConsolidateOptions {
        admission: AdmissionPolicy {
            authorized_facts: false,
            accept_error_scope: true,
            authorized_column_types: false,
        },
        ..ConsolidateOptions::default()
    }
}

fn fold(
    p: &Pipeline,
    tables: &[&str],
    target: &str,
    options: &ConsolidateOptions,
) -> ConsolidationResult {
    let tables: Vec<String> = tables.iter().map(|t| t.to_string()).collect();
    consolidate_tables(p, &tables, target, options).unwrap_or_else(|e| panic!("{e}"))
}

fn authorized(result: &ConsolidationResult, premise: &str) -> bool {
    result.admission.permitted
        && result.assumptions.iter().any(|a| a == premise)
        && result
            .admission
            .reasons
            .iter()
            .any(|r| r.code == AdmissionCode::AuthorizedPremise && r.detail == premise)
}

// ------------------------------------------------------------------------- execution admission

#[test]
fn execution_admission_admits_a_fold_resting_on_stable_per_query_calls() {
    let p = pipeline(vec![
        model(
            "a",
            ModelKind::View,
            "SELECT id, amount FROM `p.raw.orders` WHERE status = 'paid'",
        ),
        model(
            "b",
            ModelKind::Table,
            "SELECT id, amount, CURRENT_DATE() AS as_of FROM `p.d.a`",
        ),
    ]);
    let refused = fold(&p, &["a"], "b", &scoped());
    assert_eq!(refused.status, "unknown", "{}", refused.to_json());
    assert!(!refused.admission.permitted);
    assert!(
        refused
            .admission
            .reasons
            .iter()
            .any(|r| r.detail == STABLE_QUERY_REFUSAL),
        "{}",
        refused.to_json()
    );
    let admitted = fold(
        &p,
        &["a"],
        "b",
        &ConsolidateOptions {
            admit_execution: true,
            ..scoped()
        },
    );
    assert_eq!(admitted.status, "equivalent", "{}", admitted.to_json());
    assert!(
        authorized(&admitted, STABLE_QUERY_ASSUMPTION),
        "{}",
        admitted.to_json()
    );
}

/// `recent` (upstream of the target) keeps the rows whose filter is `filter`; `totals` groups them.
fn recent_totals(filter: &str) -> Pipeline {
    pipeline(vec![
        model(
            "recent",
            ModelKind::View,
            &format!("SELECT store_id, amount FROM `p.raw.orders` WHERE {filter}"),
        ),
        model(
            "totals",
            ModelKind::Table,
            "SELECT store_id, SUM(amount) AS total FROM `p.d.recent` GROUP BY store_id",
        ),
    ])
}

#[test]
fn execution_admission_reaches_a_stable_call_upstream_of_the_target() {
    let p = recent_totals("day >= DATE_SUB(CURRENT_DATE(), INTERVAL 30 DAY)");
    let refused = fold(&p, &["recent"], "totals", &scoped());
    assert_eq!(refused.status, "unknown", "{}", refused.to_json());
    assert!(!refused.admission.permitted);
    // the refusal names the option, the model and the call
    for part in [STABLE_QUERY_REFUSAL, "p.d.recent calls CURRENT_DATE"] {
        assert!(refused.reason.contains(part), "{}", refused.reason);
    }
    let options = ConsolidateOptions {
        admit_execution: true,
        ..scoped()
    };
    let admitted = fold(&p, &["recent"], "totals", &options);
    assert_eq!(admitted.status, "equivalent", "{}", admitted.to_json());
    assert!(
        authorized(&admitted, STABLE_QUERY_ASSUMPTION),
        "{}",
        admitted.to_json()
    );
}

#[test]
fn execution_admission_never_reaches_a_random_call_upstream_of_the_target() {
    for filter in ["RAND() < 0.5", "RAND() < 0.5 AND day >= CURRENT_DATE()"] {
        let p = recent_totals(filter);
        for admit_execution in [false, true] {
            let options = ConsolidateOptions {
                admit_execution,
                ..scoped()
            };
            let result = fold(&p, &["recent"], "totals", &options);
            assert_eq!(result.status, "unknown", "{}", result.to_json());
            assert!(!result.admission.permitted, "{}", result.to_json());
            for part in ["p.d.recent", "RAND"] {
                assert!(result.reason.contains(part), "{}", result.reason);
            }
        }
    }
}

#[test]
fn execution_admission_admits_a_fold_resting_on_float_aggregation_order() {
    let p = pipeline(vec![
        model(
            "a",
            ModelKind::View,
            "SELECT status, CAST(amount AS FLOAT64) AS x FROM `p.raw.orders` WHERE id > 0",
        ),
        model(
            "b",
            ModelKind::Table,
            "SELECT status, SUM(x) AS total FROM `p.d.a` GROUP BY status",
        ),
    ]);
    let refused = fold(&p, &["a"], "b", &scoped());
    assert_eq!(refused.status, "unknown", "{}", refused.to_json());
    let premise = refused
        .admission
        .reasons
        .iter()
        .find(|r| r.code == AdmissionCode::ExternalPremise)
        .map(|r| r.detail.clone())
        .expect("the float premise is refused by default");
    assert!(premise.contains("floating-point"), "{premise}");
    let admitted = fold(
        &p,
        &["a"],
        "b",
        &ConsolidateOptions {
            admit_execution: true,
            ..scoped()
        },
    );
    assert_eq!(admitted.status, "equivalent", "{}", admitted.to_json());
    assert!(authorized(&admitted, &premise), "{}", admitted.to_json());
}

#[test]
fn execution_admission_never_admits_a_truly_nondeterministic_fold() {
    let p = pipeline(vec![
        model(
            "a",
            ModelKind::View,
            "SELECT id, amount FROM `p.raw.orders` WHERE status = 'paid'",
        ),
        model("b", ModelKind::Table, "SELECT id, RAND() AS r FROM `p.d.a`"),
    ]);
    let result = fold(
        &p,
        &["a"],
        "b",
        &ConsolidateOptions {
            admit_execution: true,
            ..scoped()
        },
    );
    assert_eq!(result.status, "unknown", "{}", result.to_json());
    assert!(!result.admission.permitted);
}

// ------------------------------------------------------------------------- usage guard

fn chain() -> Pipeline {
    pipeline(vec![
        model(
            "a",
            ModelKind::View,
            "SELECT id, amount FROM `p.raw.orders` WHERE status = 'paid'",
        ),
        model("b", ModelKind::Table, "SELECT id, amount FROM `p.d.a`"),
    ])
}

fn usage(tables: &[&str]) -> Vec<UsageRef> {
    tables
        .iter()
        .map(|t| UsageRef {
            table: t.to_string(),
            source: "usage.csv".into(),
        })
        .collect()
}

#[test]
fn a_table_a_usage_export_names_is_refused_unless_allowed() {
    let p = chain();
    let tables = vec!["a".to_string()];
    let refused = consolidate_tables(
        &p,
        &tables,
        "b",
        &ConsolidateOptions {
            usage: usage(&["d.a"]),
            ..scoped()
        },
    )
    .unwrap_err();
    assert_eq!(refused.kind.code(), "externally_consumed");
    assert!(
        refused
            .message
            .starts_with("p.d.a is named by usage export usage.csv"),
        "{}",
        refused.message
    );
    let allowed = fold(
        &p,
        &["a"],
        "b",
        &ConsolidateOptions {
            usage: usage(&["d.a"]),
            allow_delete: vec!["a".into()],
            ..scoped()
        },
    );
    assert_eq!(
        allowed.to_json()["externally_consumed"],
        serde_json::json!([{"model": "p.d.a", "usage_exports": ["usage.csv"]}])
    );
    // an export naming only the target, or another table, does not stop the fold
    let unrelated = fold(
        &p,
        &["a"],
        "b",
        &ConsolidateOptions {
            usage: usage(&["b", "elsewhere.table"]),
            ..scoped()
        },
    );
    assert!(unrelated.follow_up.externally_consumed.is_empty());
    assert!(unrelated.to_json().get("externally_consumed").is_none());
}

// ------------------------------------------------------------------------- assertions

const STG_ORDERS: &str = "config {\n  type: \"view\",\n  tags: [\"daily\"],\n  assertions: {\n    uniqueKey: [\"order_id\"],\n    nonNull: [\"order_id\"],\n    rowConditions: [\"amount >= 0\"]\n  }\n}\nSELECT order_id, customer_id, amount FROM ${ref(\"orders\")} WHERE status = 'paid'\n";
/// Passes the rows through and states every check of `stg_orders`.
const REPORT_STATING: &str = "config {\n  type: \"table\",\n  assertions: {\n    uniqueKey: [\"order_id\"],\n    nonNull: [\"order_id\"],\n    rowConditions: [\"amount >= 0\"]\n  }\n}\nSELECT order_id, customer_id, amount FROM ${ref(\"stg_orders\")}\n";
/// Passes the rows through without stating the checks.
const REPORT_PLAIN: &str =
    "config { type: \"table\" }\nSELECT order_id, customer_id, amount FROM ${ref(\"stg_orders\")}\n";
/// Aggregates the checked rows away.
const REPORT_TOTALS: &str = "config { type: \"table\" }\nSELECT customer_id, SUM(amount) AS total FROM ${ref(\"stg_orders\")} GROUP BY customer_id\n";
/// A standalone assertion over the folded table.
const PAID_POSITIVE: &str =
    "config { type: \"assertion\" }\nSELECT order_id FROM ${ref(\"stg_orders\")} WHERE amount < 0\n";

fn project(stg: &str, report: &str, extra: &[(&str, &str)]) -> Pipeline {
    let mut files = BTreeMap::new();
    files.insert(
        "workflow_settings.yaml".to_string(),
        "defaultProject: p\ndefaultDataset: shop\n".to_string(),
    );
    files.insert(
        "definitions/sources/orders.sqlx".to_string(),
        "config { type: \"declaration\", database: \"p\", schema: \"raw\", name: \"orders\" }\n"
            .to_string(),
    );
    files.insert(
        "definitions/staging/stg_orders.sqlx".to_string(),
        stg.to_string(),
    );
    files.insert(
        "definitions/marts/orders_report.sqlx".to_string(),
        report.to_string(),
    );
    for (path, text) in extra {
        files.insert(path.to_string(), text.to_string());
    }
    let mut schema = SourceSchema::new();
    let mut columns = indexmap::IndexMap::new();
    for (c, t) in [
        ("order_id", "INT64"),
        ("customer_id", "INT64"),
        ("amount", "NUMERIC"),
        ("status", "STRING"),
    ] {
        columns.insert(c.to_string(), t.to_string());
    }
    schema.insert("p.raw.orders".into(), columns);
    load_from_files(&files, Some(schema)).unwrap()
}

fn migrating() -> ConsolidateOptions {
    ConsolidateOptions {
        migrate_assertions: true,
        ..scoped()
    }
}

fn statuses(result: &ConsolidationResult) -> Vec<(String, String)> {
    result
        .follow_up
        .migrated_assertions
        .iter()
        .map(|e| {
            (
                e["status"].as_str().unwrap().to_string(),
                e["target"]["kind"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[test]
fn a_standalone_assertion_on_a_folded_table_does_not_block_the_fold() {
    let p = project(
        STG_ORDERS,
        REPORT_PLAIN,
        &[("definitions/assertions/paid_positive.sqlx", PAID_POSITIVE)],
    );
    let result = fold(&p, &["stg_orders"], "orders_report", &scoped());
    assert_eq!(result.folded, vec!["p.shop.stg_orders"]);
    let readers = &result.follow_up.assertion_readers;
    assert_eq!(readers.len(), 1, "{readers:?}");
    assert_eq!(readers[0]["model"], "p.shop.paid_positive");
    assert_eq!(
        readers[0]["reads"],
        serde_json::json!(["p.shop.stg_orders"])
    );
    assert_eq!(readers[0]["status"], "dropped");
    assert!(readers[0].get("sql").is_none());
    assert!(
        result
            .notes
            .iter()
            .any(|n| n.contains("the assertion p.shop.paid_positive reads p.shop.stg_orders")),
        "{:?}",
        result.notes
    );
    // without --migrate-assertions the inline checks are listed as dropped, one per check
    let dropped = &result.follow_up.dropped_assertions;
    let kinds: Vec<&str> = dropped
        .iter()
        .map(|d| d["check"]["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        ["uniqueKey", "nonNull", "rowConditions"],
        "{dropped:?}"
    );
    assert_eq!(
        dropped[0]["path"], "definitions/staging/stg_orders.sqlx",
        "{dropped:?}"
    );
    assert!(result
        .notes
        .contains(&"p.shop.stg_orders declared assertions that are dropped with it".to_string()));
    let json = result.to_json();
    assert!(json.get("migrated_assertions").is_none());
    assert!(json.get("migrate_assertions").is_none());
    assert_eq!(json["dropped_assertions"].as_array().unwrap().len(), 3);
}

#[test]
fn a_data_model_reading_a_folded_table_still_blocks_the_fold() {
    let p = project(
        STG_ORDERS,
        REPORT_PLAIN,
        &[
            ("definitions/assertions/paid_positive.sqlx", PAID_POSITIVE),
            (
                "definitions/marts/other.sqlx",
                "config { type: \"table\" }\nSELECT order_id FROM ${ref(\"stg_orders\")}\n",
            ),
        ],
    );
    let refused = consolidate_tables(&p, &["stg_orders".to_string()], "orders_report", &scoped())
        .unwrap_err();
    assert_eq!(refused.kind.code(), "still_read_outside");
    assert_eq!(
        refused.readers,
        BTreeMap::from([(
            "p.shop.stg_orders".to_string(),
            vec!["p.shop.other".to_string()]
        )])
    );
}

#[test]
fn a_table_only_an_assertion_reads_has_nothing_to_fold_into() {
    let p = project(
        STG_ORDERS,
        "config { type: \"table\" }\nSELECT order_id FROM ${ref(\"orders\")}\n",
        &[("definitions/assertions/paid_positive.sqlx", PAID_POSITIVE)],
    );
    let refused = consolidate_tables(&p, &["stg_orders".to_string()], "orders_report", &scoped())
        .unwrap_err();
    assert_eq!(refused.kind.code(), "unreferenced_table");
}

#[test]
fn migrating_rewrites_a_standalone_assertion_to_read_what_the_folded_table_read() {
    let p = project(
        STG_ORDERS,
        REPORT_STATING,
        &[("definitions/assertions/paid_positive.sqlx", PAID_POSITIVE)],
    );
    let result = fold(&p, &["stg_orders"], "orders_report", &migrating());
    let reader = &result.follow_up.assertion_readers[0];
    assert_eq!(reader["status"], "migrated", "{reader}");
    let sql = reader["sql"].as_str().unwrap();
    assert!(sql.starts_with("WITH stg_orders AS"), "{sql}");
    assert!(sql.contains("raw"), "{sql}");
    assert!(result.follow_up.migrate_assertions);
    assert_eq!(result.to_json()["migrate_assertions"], true);
}

#[test]
fn migrating_finds_the_checks_subsumed_by_a_target_that_states_them() {
    let p = project(STG_ORDERS, REPORT_STATING, &[]);
    let result = fold(&p, &["stg_orders"], "orders_report", &migrating());
    assert_eq!(
        statuses(&result),
        vec![("subsumed".to_string(), "config".to_string()); 3],
        "{}",
        result.to_json()
    );
    assert!(result.follow_up.dropped_assertions.is_empty());
    assert!(result.follow_up.assertion_files.is_empty());
    assert!(!result.notes.iter().any(|n| n.contains("dropped with it")));
}

#[test]
fn migrating_moves_the_checks_into_the_config_of_a_target_that_returns_the_rows() {
    let p = project(STG_ORDERS, REPORT_PLAIN, &[]);
    let result = fold(&p, &["stg_orders"], "orders_report", &migrating());
    assert_eq!(
        statuses(&result),
        vec![("migrated".to_string(), "config".to_string()); 3],
        "{}",
        result.to_json()
    );
    let entry = &result.follow_up.migrated_assertions[0];
    assert_eq!(entry["target"]["model"], "p.shop.orders_report");
    assert_eq!(
        entry["target"]["path"],
        "definitions/marts/orders_report.sqlx"
    );
}

#[test]
fn migrating_proposes_a_standalone_assertion_when_the_target_aggregates_the_rows_away() {
    let p = project(STG_ORDERS, REPORT_TOTALS, &[]);
    let result = fold(&p, &["stg_orders"], "orders_report", &migrating());
    assert!(
        !statuses(&result).is_empty()
            && statuses(&result)
                .iter()
                .all(|(s, k)| s == "migrated" && k == "standalone"),
        "{}",
        result.to_json()
    );
    let files = &result.follow_up.assertion_files;
    assert_eq!(files.len(), 2, "{files:?}");
    assert_eq!(
        files[0]["path"],
        "definitions/staging/stg_orders_assertions_uniqueKey_0.sqlx"
    );
    assert_eq!(files[0]["migrated_from"], "p.shop.stg_orders");
    let text = files[0]["text"].as_str().unwrap();
    assert!(
        text.starts_with("config {\n  type: \"assertion\",\n  tags: [\"daily\"],"),
        "{text}"
    );
    assert!(
        text.contains("when the consolidation folded it away"),
        "{text}"
    );
    assert!(text.contains("kumosql_migrated_rows"), "{text}");
    assert!(result.follow_up.dropped_assertions.is_empty());
}

#[test]
fn migrating_lists_the_checks_it_cannot_settle_as_dropped() {
    // the folded table's columns are not known, so a row condition cannot be placed
    let stg = "config {\n  type: \"view\",\n  assertions: { rowConditions: [\"amount >= 0\"] }\n}\nSELECT * FROM ${ref(\"orders\")}\n";
    let p = project(stg, REPORT_TOTALS, &[]);
    let result = fold(&p, &["stg_orders"], "orders_report", &migrating());
    assert!(result.follow_up.migrated_assertions.is_empty());
    let dropped = &result.follow_up.dropped_assertions;
    assert_eq!(dropped.len(), 1, "{dropped:?}");
    assert_eq!(dropped[0]["check"]["kind"], "rowConditions");
    assert!(dropped[0]["why"]
        .as_str()
        .unwrap()
        .starts_with("neither the target nor a standalone assertion"));
    assert!(result
        .notes
        .contains(&"p.shop.stg_orders declared assertions that are dropped with it".to_string()));
}
