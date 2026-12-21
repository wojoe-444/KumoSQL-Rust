//! The keep-set of a reduction: `keep auto`, usage exports, protected patterns, per-action
//! overrides, the preview and a saved keep-set. Synthetic projects, offline.

use std::collections::BTreeMap;

use kumosql_refactor::project_reduction::keep_set::{KeepPolicy, KeepSet, UsageRef};
use kumosql_refactor::project_reduction::{reduce_files, ProjectReduction, ReduceOptions};
use serde_json::{json, Value};

fn project() -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    let mut put = |path: &str, text: &str| {
        files.insert(path.to_string(), text.to_string());
    };
    put(
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: d\n",
    );
    put(
        "definitions/orders.sqlx",
        "config { type: \"declaration\", database: \"p\", schema: \"raw\", name: \"orders\" }\n",
    );
    put(
        "definitions/stage.sqlx",
        "config { type: \"view\" }\nSELECT id, amount, status FROM ${ref(\"orders\")} WHERE status = 'paid'\n",
    );
    put(
        "definitions/report.sqlx",
        "config { type: \"table\" }\nSELECT id, amount FROM ${ref(\"stage\")} WHERE amount > 10\n",
    );
    // read by nothing: a dashboard outside the project may use it
    put(
        "definitions/dash_feed.sqlx",
        "config { type: \"table\", schema: \"reporting\" }\nSELECT id FROM ${ref(\"orders\")}\n",
    );
    // read only by an assertion
    put(
        "definitions/audited.sqlx",
        "config { type: \"table\" }\nSELECT id, amount FROM ${ref(\"orders\")}\n",
    );
    put(
        "definitions/audited_not_null.sqlx",
        "config { type: \"assertion\" }\nSELECT id FROM ${ref(\"audited\")} WHERE id IS NULL\n",
    );
    // read by a kept table
    put(
        "definitions/scratch_copy.sqlx",
        "config { type: \"table\" }\nSELECT id FROM ${ref(\"orders\")} WHERE id > 5\n",
    );
    files
}

fn options(policy: KeepPolicy) -> ReduceOptions {
    ReduceOptions {
        source_columns: json!({"p.raw.orders": {"columns": {"id": "INT64", "amount": "INT64", "status": "STRING"}}})
            .as_object()
            .unwrap()
            .clone(),
        max_seconds: 120.0,
        keep_policy: policy,
        ..ReduceOptions::default()
    }
}

fn usage(tables: &[&str]) -> Vec<UsageRef> {
    tables
        .iter()
        .map(|t| UsageRef {
            table: (*t).to_string(),
            source: "bi_views.csv".into(),
        })
        .collect()
}

fn run(keep: &[&str], policy: KeepPolicy) -> ProjectReduction {
    let keep: Vec<String> = keep.iter().map(|k| k.to_string()).collect();
    reduce_files(project(), &keep, &options(policy)).unwrap()
}

fn removed(r: &ProjectReduction) -> Vec<String> {
    r.removed
        .iter()
        .map(|e| e["model"].as_str().unwrap().to_string())
        .collect()
}

fn gone(r: &ProjectReduction, name: &str) -> bool {
    removed(r).iter().any(|m| m.ends_with(name))
}

fn names(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_string())
        .collect()
}

#[test]
fn without_usage_an_unread_table_is_deleted() {
    let r = run(&["report"], KeepPolicy::default());
    assert!(gone(&r, "dash_feed"), "{:?}", removed(&r));
}

#[test]
fn a_usage_export_protects_an_unread_table_from_deletion() {
    let r = run(
        &["report"],
        KeepPolicy {
            usage: usage(&["reporting.dash_feed"]),
            ..KeepPolicy::default()
        },
    );
    assert!(!gone(&r, "dash_feed"), "{:?}", removed(&r));
    assert!(r.verified);
    let doc = r.to_json();
    let roots = names(&doc["keep_set"]["auto_roots"]["usage_exports"]);
    assert_eq!(roots.len(), 1);
    assert!(roots[0].ends_with("dash_feed"));
    let refused = doc["keep_refusals"]["refused"].as_array().unwrap();
    assert_eq!(refused.len(), 1);
    assert!(refused[0]["evidence"][0]
        .as_str()
        .unwrap()
        .contains("bi_views.csv"));
    assert!(refused[0]["allow_with"]
        .as_str()
        .unwrap()
        .starts_with("--allow-delete"));
}

#[test]
fn a_usage_export_protects_a_foldable_table_from_folding() {
    let folded = run(&["report"], KeepPolicy::default());
    assert!(
        gone(&folded, "stage"),
        "stage should fold: {:?}",
        removed(&folded)
    );
    let r = run(
        &["report"],
        KeepPolicy {
            usage: usage(&["`p.d.stage`"]),
            ..KeepPolicy::default()
        },
    );
    assert!(!gone(&r, "stage"), "{:?}", removed(&r));
    assert!(r.verified);
}

#[test]
fn a_usage_name_that_fits_several_actions_protects_all_of_them() {
    let r = run(
        &["report"],
        KeepPolicy {
            usage: usage(&["audited", "no_such_table"]),
            ..KeepPolicy::default()
        },
    );
    assert!(!gone(&r, "audited"));
    let doc = r.to_json();
    assert_eq!(doc["usage_exports"]["unmatched"], json!(["no_such_table"]));
}

#[test]
fn a_protected_pattern_keeps_matching_actions() {
    for policy in [
        KeepPolicy {
            protect_schemas: vec!["Reporting".into()],
            ..KeepPolicy::default()
        },
        KeepPolicy {
            protect_names: vec!["dash_*".into()],
            ..KeepPolicy::default()
        },
    ] {
        let r = run(&["report"], policy);
        assert!(!gone(&r, "dash_feed"), "{:?}", removed(&r));
        let doc = r.to_json();
        assert_eq!(names(&doc["keep_set"]["auto_roots"]["protected"]).len(), 1);
        assert!(doc["keep_set"]["auto_roots"]["usage_exports"]
            .as_array()
            .unwrap()
            .is_empty());
    }
    let none = run(
        &["report"],
        KeepPolicy {
            protect_names: vec!["other_*".into()],
            ..KeepPolicy::default()
        },
    );
    assert!(gone(&none, "dash_feed"));
}

#[test]
fn an_assertion_does_not_count_as_a_reader_for_auto() {
    let r = run(&["auto"], KeepPolicy::default());
    let doc = r.to_json();
    let no_readers = names(&doc["keep_set"]["auto_roots"]["no_readers"]);
    let has = |n: &str| no_readers.iter().any(|k| k.ends_with(n));
    assert!(has("audited"), "{no_readers:?}");
    assert!(has("dash_feed"));
    assert!(has("report"));
    assert!(has("scratch_copy"));
    assert!(!has("stage"), "report reads stage: {no_readers:?}");
    assert!(!has("audited_not_null"), "assertions are not outputs");
    assert!(doc["keep_set"]["explicit"].as_array().unwrap().is_empty());
}

#[test]
fn explicit_keeps_still_work_next_to_auto() {
    let r = run(&["stage", "auto"], KeepPolicy::default());
    let doc = r.to_json();
    assert_eq!(names(&doc["keep_set"]["explicit"]).len(), 1);
    assert!(names(&doc["keep_set"]["auto_roots"]["no_readers"])
        .iter()
        .all(|k| !k.ends_with("stage")));
    assert!(r.keep.iter().any(|k| k.ends_with("stage")));
}

#[test]
fn the_preview_groups_deletions_by_reason_with_evidence() {
    let r = run(
        &["report"],
        KeepPolicy {
            preview: true,
            usage: usage(&["reporting.dash_feed"]),
            ..KeepPolicy::default()
        },
    );
    assert!(r.files.is_empty() && r.proofs.is_empty());
    let doc = r.to_json();
    assert_eq!(doc["preview"], true);
    assert_eq!(doc["verdict"], "unknown");
    let groups = doc["deletion_groups"].as_array().unwrap();
    let group = |reason: &str| -> Vec<Value> {
        groups
            .iter()
            .find(|g| g["reason"] == reason)
            .map(|g| g["items"].as_array().unwrap().clone())
            .unwrap_or_default()
    };
    let only_assertions = group("only_assertion_readers");
    assert_eq!(only_assertions.len(), 1);
    assert!(only_assertions[0]["model"]
        .as_str()
        .unwrap()
        .ends_with("audited"));
    assert!(only_assertions[0]["evidence"]
        .to_string()
        .contains("read only by assertions"));
    assert!(only_assertions[0]["evidence"]
        .to_string()
        .contains("not referenced by any usage export"));
    assert_eq!(only_assertions[0]["in_usage_export"], false);
    assert!(group("no_readers")
        .iter()
        .any(|i| i["model"].as_str().unwrap().ends_with("scratch_copy")));
    assert!(group("no_readers")
        .iter()
        .all(|i| !i["model"].as_str().unwrap().ends_with("dash_feed")));
    assert!(!group("folded").is_empty(), "{doc}");
    assert!(group("folded")[0]["evidence"]
        .to_string()
        .contains("folded into"));
    assert_eq!(group("assertion_dropped").len(), 1);
}

#[test]
fn a_saved_keep_set_gives_the_same_reduction() {
    let first = run(
        &["auto"],
        KeepPolicy {
            usage: usage(&["reporting.dash_feed"]),
            protect_names: vec!["audited".into()],
            ..KeepPolicy::default()
        },
    );
    let saved: Value = serde_json::from_str(&first.to_json()["keep_set"].to_string()).unwrap();
    let set = KeepSet::from_json(&saved).unwrap();
    assert!(!set.no_readers.is_empty() && !set.usage_exports.is_empty());
    let second = run(
        &[],
        KeepPolicy {
            keep_file: Some(set),
            ..KeepPolicy::default()
        },
    );
    assert_eq!(second.to_json()["keep_set"], first.to_json()["keep_set"]);
    assert_eq!(removed(&second), removed(&first));
    assert_eq!(second.keep.len(), first.keep.len());
    // a whole earlier report is accepted too
    let whole = KeepSet::from_json(&first.to_json()).unwrap();
    assert_eq!(whole.to_json(), saved);
}

#[test]
fn allow_delete_overrides_a_usage_export_for_one_action() {
    let policy = |allow: &[&str]| KeepPolicy {
        usage: usage(&["reporting.dash_feed", "audited"]),
        allow_delete: allow.iter().map(|a| a.to_string()).collect(),
        ..KeepPolicy::default()
    };
    let refused = run(&["report"], policy(&[]));
    assert!(!gone(&refused, "dash_feed") && !gone(&refused, "audited"));
    let allowed = run(&["report"], policy(&["dash_feed"]));
    assert!(gone(&allowed, "dash_feed"), "{:?}", removed(&allowed));
    assert!(!gone(&allowed, "audited"));
    let doc = allowed.to_json();
    let reported = doc["keep_refusals"]["allowed"].as_array().unwrap();
    assert_eq!(reported.len(), 1);
    assert!(reported[0]["model"]
        .as_str()
        .unwrap()
        .ends_with("dash_feed"));
    let item = doc["deletion_groups"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|g| g["items"].as_array().unwrap().clone())
        .find(|i| i["model"].as_str().unwrap().ends_with("dash_feed"))
        .unwrap();
    assert_eq!(item["in_usage_export"], true);
}

#[test]
fn nothing_to_keep_is_an_error() {
    let err = reduce_files(project(), &[], &options(KeepPolicy::default())).unwrap_err();
    assert!(err.0.contains("keep"), "{err}");
}

#[test]
fn a_usage_export_alone_is_a_keep_root() {
    let r = run(
        &[],
        KeepPolicy {
            usage: usage(&["reporting.dash_feed"]),
            ..KeepPolicy::default()
        },
    );
    assert!(!gone(&r, "dash_feed"), "{:?}", removed(&r));
    let doc = r.to_json();
    assert!(names(&doc["keep_set"]["explicit"]).is_empty());
    let roots = names(&doc["keep_set"]["auto_roots"]["usage_exports"]);
    assert_eq!(roots.len(), 1, "{doc}");
}

#[test]
fn a_protected_pattern_alone_is_a_keep_root() {
    let r = run(
        &[],
        KeepPolicy {
            protect_schemas: vec!["reporting".into()],
            ..KeepPolicy::default()
        },
    );
    assert!(!gone(&r, "dash_feed"), "{:?}", removed(&r));
    assert!(!names(&r.to_json()["keep_set"]["auto_roots"]["protected"]).is_empty());
}

#[test]
fn a_usage_export_that_matches_nothing_leaves_an_empty_keep_set() {
    let err = reduce_files(
        project(),
        &[],
        &options(KeepPolicy {
            usage: usage(&["no_such_schema.no_such_table"]),
            ..KeepPolicy::default()
        }),
    )
    .unwrap_err();
    assert_eq!(
        err.0,
        kumosql_refactor::project_reduction::keep_set::EMPTY_KEEP_SET
    );
}
