//! Intermediate tables with inline `assertions`: one whose checks a table that stays already
//! states on proved-equal rows goes without `--migrate-assertions`; one whose checks nothing else
//! states stays without it, and with it goes, its checks moved into the config of a table that
//! stays or into new standalone assertion files. Strict mode keeps every such table, and an
//! assertion that supplies a fact a proof used is never moved. Synthetic projects, offline.

use std::collections::BTreeMap;

use kumosql_prover::admission::AdmissionPolicy;
use kumosql_refactor::project_reduction::verify::verify_states;
use kumosql_refactor::project_reduction::{
    reduce_files, reduce_project, AssertionMode, ProjectReduction, ReduceOptions,
};
use serde_json::{json, Value};

const STG_ORDERS: &str = "config {\n  type: \"view\",\n  assertions: {\n    uniqueKey: [\"order_id\"],\n    nonNull: [\"order_id\"],\n    rowConditions: [\"amount >= 0\"]\n  }\n}\nSELECT order_id, customer_id, amount FROM ${ref(\"orders\")}\n";
/// States every check of `stg_orders` on the same rows.
const ORDERS_REPORT: &str = "config {\n  type: \"table\",\n  assertions: {\n    uniqueKey: [\"order_id\"],\n    nonNull: [\"order_id\"],\n    rowConditions: [\"amount >= 0\"]\n  }\n}\nSELECT order_id, customer_id, amount FROM ${ref(\"stg_orders\")}\n";
/// The checks of `stg_events` read rows the kept output aggregates away.
const STG_EVENTS: &str = "config {\n  type: \"view\",\n  tags: [\"daily\"],\n  assertions: {\n    uniqueKey: [\"event_id\"],\n    nonNull: [\"user_id\"],\n    rowConditions: [\"event_ts IS NOT NULL\"]\n  }\n}\nSELECT event_id, user_id, event_ts FROM ${ref(\"events\")} WHERE kind = 'click'\n";
const DAILY_CLICKS: &str = "config { type: \"table\" }\nSELECT user_id, COUNT(*) AS clicks FROM ${ref(\"stg_events\")} GROUP BY user_id\n";
/// The kept output passes the asserted column through unchanged, without stating the check.
const STG_CUSTOMERS: &str = "config {\n  type: \"view\",\n  assertions: { nonNull: [\"customer_id\"] }\n}\nSELECT customer_id, name FROM ${ref(\"customers\")}\n";
const CUSTOMER_NAMES: &str = "config { type: \"table\" }\nSELECT customer_id, name AS customer_name FROM ${ref(\"stg_customers\")}\n";

fn project() -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    let mut put = |path: &str, text: &str| {
        files.insert(path.to_string(), text.to_string());
    };
    put(
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: shop_marts\n",
    );
    for name in ["orders", "customers", "events"] {
        put(
            &format!("definitions/sources/{name}.sqlx"),
            &format!(
                "config {{ type: \"declaration\", database: \"p\", schema: \"shop\", name: \"{name}\" }}\n"
            ),
        );
    }
    put("definitions/staging/stg_orders.sqlx", STG_ORDERS);
    put("definitions/marts/orders_report.sqlx", ORDERS_REPORT);
    put("definitions/staging/stg_events.sqlx", STG_EVENTS);
    put("definitions/marts/daily_clicks.sqlx", DAILY_CLICKS);
    put("definitions/staging/stg_customers.sqlx", STG_CUSTOMERS);
    put("definitions/marts/customer_names.sqlx", CUSTOMER_NAMES);
    files
}

fn options(migrate: bool) -> ReduceOptions {
    let sources = json!({
        "p.shop.orders": {"columns": {"order_id": "INT64", "customer_id": "INT64", "amount": "NUMERIC"}},
        "p.shop.customers": {"columns": {"customer_id": "INT64", "name": "STRING"}},
        "p.shop.events": {"columns": {"event_id": "INT64", "user_id": "INT64", "event_ts": "TIMESTAMP", "kind": "STRING"}},
    });
    ReduceOptions {
        source_columns: sources.as_object().unwrap().clone(),
        max_seconds: 120.0,
        migrate_assertions: migrate,
        ..ReduceOptions::default()
    }
}

fn run(keep: &[&str], options: &ReduceOptions) -> ProjectReduction {
    let keep: Vec<String> = keep.iter().map(|s| s.to_string()).collect();
    reduce_files(project(), &keep, options).unwrap()
}

fn removed(r: &ProjectReduction, name: &str) -> bool {
    r.removed
        .iter()
        .any(|e| e["model"].as_str().is_some_and(|m| m.ends_with(name)))
}

fn migrated<'a>(r: &'a ProjectReduction, name: &str) -> Vec<&'a Value> {
    r.migrated_assertions
        .iter()
        .filter(|e| e["model"].as_str().is_some_and(|m| m.ends_with(name)))
        .collect()
}

fn retained(r: &ProjectReduction, name: &str) -> Option<Value> {
    r.retained_assertions
        .iter()
        .find(|e| {
            e["kind"] == "config_assertions"
                && e["model"].as_str().is_some_and(|m| m.ends_with(name))
        })
        .cloned()
}

fn file<'a>(
    r: &'a ProjectReduction,
    suffix: &str,
) -> Option<&'a kumosql_refactor::project_reduction::FileChange> {
    r.files.iter().find(|f| f.path.ends_with(suffix))
}

#[test]
fn an_intermediate_whose_checks_a_survivor_states_goes_without_migration() {
    let r = run(&["orders_report"], &options(false));
    assert!(r.verified, "{}", r.to_json());
    assert!(removed(&r, "stg_orders"), "{:?} {:?}", r.removed, r.notes);
    let entries = migrated(&r, "stg_orders");
    assert_eq!(entries.len(), 3, "{entries:?}");
    for entry in &entries {
        assert_eq!(entry["status"], "subsumed", "{entry}");
        assert_eq!(entry["target"]["kind"], "config");
        assert_eq!(entry["target"]["model"], "p.shop_marts.orders_report");
        assert_eq!(entry["reproved"], true, "{entry}");
    }
    let kinds: Vec<&str> = entries
        .iter()
        .map(|e| e["check"]["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["uniqueKey", "nonNull", "rowConditions"]);
    // nothing was written for them, and no assertion is reported dropped
    assert!(file(&r, "orders_report.sqlx").is_none_or(
        |f| !f.after.contains("assertions: {") || f.after.matches("uniqueKey").count() == 1
    ));
    assert!(!dropped(&r, "stg_orders"), "{:?}", r.dropped_assertions);
    assert!(!r.migrate_assertions);
    assert_eq!(
        r.to_json()["migrated_assertions"].as_array().unwrap().len(),
        3
    );
}

#[test]
fn an_intermediate_whose_checks_nothing_states_stays_without_migration() {
    let r = run(&["daily_clicks", "customer_names"], &options(false));
    assert!(r.verified, "{}", r.to_json());
    for name in ["stg_events", "stg_customers"] {
        assert!(!removed(&r, name), "{name}: {:?}", r.removed);
        let kept = retained(&r, name).unwrap_or_else(|| panic!("{name} is retained"));
        assert_eq!(kept["handling"], "proved_same_rows");
        assert_eq!(
            kept["kept_by"][0]["kind"],
            "config_assertions_on_kept_table"
        );
    }
    assert!(
        r.migrated_assertions.is_empty(),
        "{:?}",
        r.migrated_assertions
    );
    assert!(!dropped(&r, "stg_events") && !dropped(&r, "stg_customers"));
}

#[test]
fn with_migration_checks_move_into_the_config_of_a_survivor_with_the_same_rows() {
    let r = run(&["customer_names"], &options(true));
    assert!(r.verified, "{}", r.to_json());
    assert!(
        removed(&r, "stg_customers"),
        "{:?} {:?}",
        r.removed,
        r.notes
    );
    let entries = migrated(&r, "stg_customers");
    assert_eq!(entries.len(), 1, "{entries:?}");
    let entry = entries[0];
    assert_eq!(entry["status"], "migrated");
    assert_eq!(
        entry["check"],
        json!({"kind": "nonNull", "column": "customer_id"})
    );
    assert_eq!(entry["target"]["kind"], "config");
    assert_eq!(entry["target"]["model"], "p.shop_marts.customer_names");
    assert_eq!(
        entry["target"]["path"],
        "definitions/marts/customer_names.sqlx"
    );
    assert_eq!(entry["reproved"], true);
    let changed = file(&r, "customer_names.sqlx").expect("the survivor's config is patched");
    assert_eq!(changed.action, "modify");
    assert!(
        changed
            .after
            .contains("assertions: { nonNull: [\"customer_id\"] }"),
        "{}",
        changed.after
    );
    // the folded table is deleted
    assert_eq!(file(&r, "stg_customers.sqlx").unwrap().action, "delete");
    assert!(r.migrate_assertions);
}

#[test]
fn with_migration_checks_on_rows_no_survivor_keeps_become_standalone_assertions() {
    let r = run(&["daily_clicks"], &options(true));
    assert!(r.verified, "{}", r.to_json());
    assert!(removed(&r, "stg_events"), "{:?} {:?}", r.removed, r.notes);
    let entries = migrated(&r, "stg_events");
    assert_eq!(entries.len(), 3, "{entries:?}");
    for entry in &entries {
        assert_eq!(entry["status"], "migrated");
        assert_eq!(entry["target"]["kind"], "standalone");
        assert_eq!(entry["reproved"], true);
    }
    assert_eq!(
        entries[0]["target"]["path"],
        "definitions/staging/stg_events_assertions_uniqueKey_0.sqlx"
    );
    assert_eq!(
        entries[1]["target"]["path"],
        "definitions/staging/stg_events_assertions_rowConditions.sqlx"
    );
    assert_eq!(entries[2]["target"], entries[1]["target"]);
    let unique = file(&r, "stg_events_assertions_uniqueKey_0.sqlx").unwrap();
    assert_eq!(unique.action, "add");
    assert!(unique
        .after
        .starts_with("config {\n  type: \"assertion\",\n  tags: [\"daily\"],"));
    assert!(
        unique.after.contains("${ref(\"events\")}"),
        "{}",
        unique.after
    );
    assert!(
        unique.after.contains("index_row_count > 1"),
        "{}",
        unique.after
    );
    let rows = file(&r, "stg_events_assertions_rowConditions.sqlx").unwrap();
    assert!(
        rows.after
            .contains("'user_id IS NOT NULL' AS failing_row_condition"),
        "{}",
        rows.after
    );
    assert!(
        rows.after.contains("NOT (event_ts IS NOT NULL)"),
        "{}",
        rows.after
    );
    // the source the assertions read stays declared
    assert!(file(&r, "sources/events.sqlx").is_none());
    let doc = r.to_json();
    assert!(doc["added"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["kind"] == "assertion" && a["migrated_from"] == "p.shop_marts.stg_events"));
}

#[test]
fn strict_mode_keeps_every_table_with_inline_assertions() {
    let r = run(
        &["daily_clicks", "customer_names", "orders_report"],
        &ReduceOptions {
            assertions: AssertionMode::Strict,
            ..options(true)
        },
    );
    assert!(r.verified, "{}", r.to_json());
    assert!(
        r.migrated_assertions.is_empty(),
        "{:?}",
        r.migrated_assertions
    );
    assert!(!r.migrate_assertions, "strict mode migrates nothing");
    for name in ["stg_events", "stg_customers", "stg_orders"] {
        assert!(!removed(&r, name), "{name}");
        let kept = retained(&r, name).unwrap();
        assert_eq!(kept["kept_by"][0]["kind"], "strict_mode");
    }
    assert!(r.dropped_assertions.is_empty());
}

#[test]
fn dry_run_writes_nothing_and_apply_writes_the_moved_assertions() {
    let dir = tempfile::tempdir().unwrap();
    for (path, text) in project() {
        let full = dir.path().join(&path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, text).unwrap();
    }
    let r = reduce_project(dir.path(), &["daily_clicks".to_string()], &options(true)).unwrap();
    assert!(r.verified, "{}", r.to_json());
    let emitted = dir
        .path()
        .join("definitions/staging/stg_events_assertions_uniqueKey_0.sqlx");
    assert!(!emitted.exists(), "a dry run writes nothing");
    assert!(dir
        .path()
        .join("definitions/staging/stg_events.sqlx")
        .exists());
    r.apply(dir.path()).unwrap();
    assert!(emitted.exists());
    assert!(dir
        .path()
        .join("definitions/staging/stg_events_assertions_rowConditions.sqlx")
        .exists());
    assert!(!dir
        .path()
        .join("definitions/staging/stg_events.sqlx")
        .exists());
    // the applied project reduces to itself: the moved assertions load and stay
    let again = reduce_project(dir.path(), &["daily_clicks".to_string()], &options(true)).unwrap();
    assert!(again.verified, "{}", again.to_json());
    assert!(again.migrated_assertions.is_empty());
    assert!(again.retained_assertions.iter().any(|e| e["model"]
        .as_str()
        .unwrap()
        .ends_with("stg_events_assertions_uniqueKey_0")));
}

#[test]
fn an_assertion_that_supplies_a_fact_a_proof_used_is_never_moved() {
    let mut files = BTreeMap::new();
    files.insert(
        "workflow_settings.yaml".to_string(),
        "defaultProject: p\ndefaultDataset: d\n".to_string(),
    );
    files.insert(
        "definitions/customers.sqlx".to_string(),
        "config { type: \"declaration\", database: \"p\", schema: \"shop\", name: \"customers\" }\n".to_string(),
    );
    files.insert(
        "definitions/customers_unique.sqlx".to_string(),
        "config { type: \"assertion\" }\nSELECT customer_id FROM ${ref(\"customers\")} GROUP BY customer_id HAVING COUNT(*) > 1\n".to_string(),
    );
    files.insert(
        "definitions/dedup.sqlx".to_string(),
        "config { type: \"view\", assertions: { nonNull: [\"customer_id\"] } }\nSELECT DISTINCT customer_id, name FROM ${ref(\"customers\")}\n".to_string(),
    );
    files.insert(
        "definitions/plain.sqlx".to_string(),
        "config { type: \"view\" }\nSELECT customer_id, name FROM ${ref(\"customers\")}\n"
            .to_string(),
    );
    files.insert(
        "definitions/report.sqlx".to_string(),
        "config { type: \"table\" }\nSELECT d.customer_id, d.name, p.name AS plain_name FROM ${ref(\"dedup\")} d JOIN ${ref(\"plain\")} p ON d.customer_id = p.customer_id\n".to_string(),
    );
    let sources = json!({
        "p.shop.customers": {"columns": {"customer_id": "INT64", "name": "STRING"}, "key": ["customer_id"]},
    });
    let options = ReduceOptions {
        source_columns: sources.as_object().unwrap().clone(),
        max_seconds: 120.0,
        migrate_assertions: true,
        admission: AdmissionPolicy {
            authorized_facts: true,
            ..AdmissionPolicy::default()
        },
        ..ReduceOptions::default()
    };
    let r = reduce_files(files, &["report".to_string()], &options).unwrap();
    assert!(r.verified, "{}", r.to_json());
    // the assertion behind the key stays as written, and is no candidate for moving
    let kept = r
        .retained_assertions
        .iter()
        .find(|e| e["model"] == "p.d.customers_unique")
        .expect("the fact's assertion stays");
    assert_eq!(kept["handling"], "as_written");
    assert!(kept["kept_by"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["kind"] == "supplies_fact"));
    assert!(r
        .migrated_assertions
        .iter()
        .all(|e| e["model"] != "p.d.customers_unique"));
    assert!(!r
        .files
        .iter()
        .any(|f| f.path.ends_with("customers_unique.sqlx")));
    // the inline check of the folded copy moved, and re-proved, or the copy stayed
    for entry in &r.migrated_assertions {
        assert_eq!(entry["reproved"], true, "{entry}");
    }
    if !r.migrated_assertions.is_empty() {
        assert!(removed(&r, "dedup") || removed(&r, "plain"));
    }
}

fn dropped(r: &ProjectReduction, name: &str) -> bool {
    r.dropped_assertions
        .iter()
        .any(|e| e["model"].as_str().is_some_and(|m| m.ends_with(name)))
}

/// The project with a reduction's patch applied in memory, leaving out the files `skip` names.
fn head(r: &ProjectReduction, skip: &str) -> BTreeMap<String, String> {
    let mut files = project();
    for change in &r.files {
        if !skip.is_empty() && change.path.contains(skip) {
            continue;
        }
        if change.action == "delete" {
            files.remove(&change.path);
        } else {
            files.insert(change.path.clone(), change.after.clone());
        }
    }
    files
}

#[test]
fn verify_accepts_a_head_that_runs_the_moved_checks_and_flags_one_that_drops_them() {
    let keep = ["daily_clicks".to_string()];
    let r = run(&["daily_clicks"], &options(true));
    assert!(r.verified, "{}", r.to_json());
    let good = verify_states(project(), head(&r, ""), &keep, &options(false)).unwrap();
    assert_ne!(good.verdict(), "unknown", "{:?}", good.outputs);
    // the same fold without the standalone assertions loses the checks
    let bad = verify_states(project(), head(&r, "_assertions_"), &keep, &options(false)).unwrap();
    let missing = bad
        .outputs
        .iter()
        .find(|o| o.role == "retained_assertion" && o.model == "p.shop_marts.stg_events")
        .unwrap_or_else(|| panic!("{:?}", bad.outputs));
    assert_eq!(missing.label, "missing");
    assert_eq!(bad.verdict(), "unknown");
    // a moved config check is accepted the same way, and refused without the config edit
    let r = run(&["customer_names"], &options(true));
    let keep = ["customer_names".to_string()];
    let good = verify_states(project(), head(&r, ""), &keep, &options(false)).unwrap();
    assert_ne!(good.verdict(), "unknown", "{:?}", good.outputs);
    let mut dropped = head(&r, "");
    dropped.insert(
        "definitions/marts/customer_names.sqlx".into(),
        CUSTOMER_NAMES.replace("${ref(\"stg_customers\")}", "${ref(\"customers\")}"),
    );
    let bad = verify_states(project(), dropped, &keep, &options(false)).unwrap();
    assert!(
        bad.outputs
            .iter()
            .any(|o| o.role == "retained_assertion" && o.label == "missing"),
        "{:?}",
        bad.outputs
    );
}
