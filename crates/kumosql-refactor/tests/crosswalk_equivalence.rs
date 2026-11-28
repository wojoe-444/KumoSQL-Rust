//! `equivalence list|add|remove|suggest` through `pipeline_equivalence`, and what a saved entry
//! changes in a layer proof: an `equal` whole-table declaration is assumed, a `differs` or
//! `missing` record never is. Every test has its own data folder.

use std::path::Path;

use kumosql_pipeline::{load_sqlx_project, Pipeline};
use kumosql_refactor::pipeline_equivalence::{
    equivalence_add, equivalence_list, equivalence_remove, equivalence_suggest, prove_models,
    saved_declarations, ProveModelsOptions,
};
use serde_json::json;

fn write(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn copies(root: &Path) -> Pipeline {
    write(
        root,
        "workflow_settings.yaml",
        "defaultProject: proj\ndefaultDataset: an\n",
    );
    write(
        root,
        "definitions/s.sqlx",
        "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }\n",
    );
    write(
        root,
        "definitions/s2.sqlx",
        "config { type: \"declaration\", schema: \"raw\", name: \"orders_copy\" }\n",
    );
    write(root, "definitions/c.sqlx", "config { type: \"table\" }\nSELECT id, SUM(amt) AS tot FROM ${ref(\"raw\",\"orders\")} GROUP BY id\n");
    write(root, "definitions/h.sqlx", "config { type: \"table\" }\nSELECT id, SUM(amt) AS tot FROM ${ref(\"raw\",\"orders_copy\")} GROUP BY id\n");
    load_sqlx_project(root, None).unwrap()
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn add_list_and_remove_with_statuses() {
    let home = tempfile::tempdir().unwrap();
    let d = home.path();
    equivalence_add(
        d,
        "proj.raw.orders",
        "proj.raw.orders_v2",
        &strings(&["id=order_id", "amt=amount"]),
        false,
        "equal",
        None,
        None,
        None,
    )
    .unwrap();
    let differs = equivalence_add(
        d,
        "proj.raw.orders",
        "proj.raw.orders_v2",
        &strings(&["ts=ts_est"]),
        false,
        "differs",
        Some("timezone_utc_vs_est"),
        Some("SELECT 1"),
        Some("2026-11-20"),
    )
    .unwrap();
    assert_eq!(
        differs.label(),
        "proj.raw.orders differs from proj.raw.orders_v2 (ts vs ts_est) [timezone_utc_vs_est]"
    );
    equivalence_add(
        d,
        "proj.raw.orders",
        "proj.raw.orders_v2",
        &strings(&["legacy=", "=extra"]),
        false,
        "missing",
        None,
        None,
        None,
    )
    .unwrap();
    let lonely = equivalence_add(
        d,
        "proj.raw.old_report",
        "-",
        &[],
        false,
        "missing",
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(lonely.label(), "proj.raw.old_report has no counterpart");
    for (left, right, columns, status, explanation, date) in [
        (
            "a.b.c",
            "a.b.d",
            vec!["x=y"],
            "equal",
            None,
            Some("2026-13-01"),
        ),
        (
            "a.b.c",
            "a.b.d",
            vec!["x=y"],
            "equal",
            Some("rounding"),
            None,
        ),
        ("a.b.c", "-", vec!["x=y"], "equal", None, None),
        (
            "proj.raw.orders",
            "proj.raw.orders_v2",
            vec!["ts=ts"],
            "differs",
            None,
            None,
        ),
        ("a.b.c", "a.b.d", vec!["xy"], "equal", None, None),
        ("a.b.c", "a.b.d", vec!["x=y"], "unsure", None, None),
    ] {
        assert!(
            equivalence_add(
                d,
                left,
                right,
                &strings(&columns),
                false,
                status,
                explanation,
                None,
                date
            )
            .is_err(),
            "{left} {right} {columns:?}"
        );
    }
    let listed = equivalence_list(d, None, None, None).unwrap();
    let rows: Vec<(serde_json::Value, serde_json::Value)> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["status"].clone(), e["verified_at"].clone()))
        .collect();
    assert_eq!(
        rows,
        vec![
            (json!("equal"), json!(null)),
            (json!("differs"), json!("2026-11-20")),
            (json!("missing"), json!(null)),
            (json!("missing"), json!(null)),
        ]
    );
    assert_eq!(
        equivalence_list(d, Some("missing"), None, None)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(equivalence_list(d, Some("often"), None, None).is_err());
    let found = equivalence_list(d, None, Some("orders_v2"), Some("ts_est")).unwrap();
    assert_eq!(found.as_array().unwrap().len(), 1);
    assert_eq!(
        (
            &found[0]["explanation"],
            &found[0]["evidence"],
            &found[0]["counterpart"]
        ),
        (
            &json!("timezone_utc_vs_est"),
            &json!("SELECT 1"),
            &json!("proj.raw.orders")
        )
    );
    assert!(equivalence_remove(d, "proj.raw.orders_v2", None, Some("missing")).unwrap());
    assert!(
        !equivalence_remove(d, "proj.raw.orders_v2", Some("proj.raw.elsewhere"), None).unwrap()
    );
    let statuses: Vec<String> = kumosql_analysis::equivalences::load_all(d)
        .iter()
        .map(|e| e.status.clone())
        .collect();
    assert_eq!(statuses, strings(&["equal", "differs", "missing"]));
    assert!(
        equivalence_remove(d, "proj.raw.orders_v2", None, None).unwrap(),
        "without a status: every status"
    );
    let labels: Vec<String> = kumosql_analysis::equivalences::load_all(d)
        .iter()
        .map(|e| e.label())
        .collect();
    assert_eq!(labels, strings(&["proj.raw.old_report has no counterpart"]));
}

#[test]
fn a_recorded_difference_does_not_prove_two_pipelines_equal() {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let pipeline = copies(project.path());
    let d = home.path();
    let assumed = |d: &Path| {
        let (declared, _) = saved_declarations(d);
        ProveModelsOptions {
            declared,
            ..ProveModelsOptions::default()
        }
    };
    assert!(!prove_models(&pipeline, "c", "h", &assumed(d))
        .unwrap()
        .proven());
    equivalence_add(
        d,
        "proj.raw.orders",
        "proj.raw.orders_copy",
        &[],
        false,
        "differs",
        Some("currency"),
        None,
        None,
    )
    .unwrap();
    assert!(
        saved_declarations(d).0.is_empty(),
        "a differs record is never an assumption"
    );
    assert!(!prove_models(&pipeline, "c", "h", &assumed(d))
        .unwrap()
        .proven());
    equivalence_remove(d, "proj.raw.orders_copy", None, None).unwrap();
    equivalence_add(
        d,
        "proj.raw.orders",
        "proj.raw.orders_copy",
        &[],
        true,
        "equal",
        None,
        None,
        None,
    )
    .unwrap();
    let result = prove_models(&pipeline, "c", "h", &assumed(d)).unwrap();
    assert!(result.proven(), "{result:?}");
    assert!(
        result
            .equivalences
            .iter()
            .any(|e| e.contains("proj.raw.orders_copy ≡ proj.raw.orders")),
        "{:?}",
        result.equivalences
    );
    // a declaration of renamed columns needs a column rewrite this prover does not do: left out
    equivalence_add(
        d,
        "proj.raw.orders",
        "proj.raw.orders_v9",
        &strings(&["id=order_id"]),
        true,
        "equal",
        None,
        None,
        None,
    )
    .unwrap();
    let (declared, skipped) = saved_declarations(d);
    assert_eq!(declared.len(), 1);
    assert!(
        skipped[0].contains("not assumed by layer proofs"),
        "{skipped:?}"
    );
}

#[test]
fn suggest_reports_how_each_spec_matched_and_saves_nothing() {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let pipeline = copies(project.path());
    let result = equivalence_suggest(
        &pipeline,
        &strings(&["c"]),
        &strings(&["h"]),
        home.path(),
        Some(5),
        0.0,
    )
    .unwrap();
    assert_eq!(
        result["selection"],
        json!({"left": [{"spec": "c", "matched_by": "table", "tables": 1}],
               "right": [{"spec": "h", "matched_by": "table", "tables": 1}]})
    );
    assert!(result["note"]
        .as_str()
        .unwrap()
        .contains("nothing was saved"));
    assert!(std::fs::read_dir(home.path()).unwrap().next().is_none());
    let error = equivalence_suggest(
        &pipeline,
        &strings(&["nowhere"]),
        &strings(&["h"]),
        home.path(),
        None,
        0.0,
    )
    .unwrap_err();
    assert!(error.contains("nowhere matches no table"), "{error}");
    // with the sources declared equal, the two tables pair column for column
    equivalence_add(
        home.path(),
        "proj.raw.orders",
        "proj.raw.orders_copy",
        &[],
        true,
        "equal",
        None,
        None,
        None,
    )
    .unwrap();
    let declared = equivalence_suggest(
        &pipeline,
        &strings(&["c"]),
        &strings(&["h"]),
        home.path(),
        None,
        0.0,
    )
    .unwrap();
    let best = &declared["suggestions"][0];
    assert!(
        best["matched_columns"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["exact"] == true),
        "{best}"
    );
    assert!(best["command_hint"]
        .as_str()
        .unwrap()
        .starts_with("kumosql equivalence add "));
}
