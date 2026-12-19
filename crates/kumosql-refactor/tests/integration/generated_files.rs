//! A file whose header marks it as generated from a spec is left as written by a reduction and
//! refused by a consolidation, unless the caller allows edits. Synthetic projects, offline.

use std::collections::BTreeMap;

use kumosql_pipeline::generated_files::GeneratedFile;
use kumosql_pipeline::{load_from_files, Pipeline};
use kumosql_refactor::consolidate::{consolidate_tables, ConsolidateOptions};
use kumosql_refactor::project_reduction::{reduce_files, ProjectReduction, ReduceOptions};
use serde_json::json;

const HEADER: &str = "-- Generated from specs/shop.yaml. Do not edit.\n";

fn project(generated: &[&str]) -> BTreeMap<String, String> {
    let mark = |name: &str| {
        if generated.contains(&name) {
            HEADER
        } else {
            ""
        }
    };
    let mut files = BTreeMap::new();
    let mut put = |path: &str, text: String| {
        files.insert(path.to_string(), text);
    };
    put(
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: d\n".into(),
    );
    put(
        "definitions/orders.sqlx",
        "config { type: \"declaration\", database: \"p\", schema: \"raw\", name: \"orders\" }\n"
            .into(),
    );
    put(
        "definitions/stage.sqlx",
        format!(
            "{}config {{ type: \"view\" }}\nSELECT id, amount, status FROM ${{ref(\"orders\")}} WHERE status = 'paid'\n",
            mark("stage")
        ),
    );
    put(
        "definitions/report.sqlx",
        format!(
            "{}config {{ type: \"table\" }}\n-- the report\nSELECT id, amount FROM ${{ref(\"stage\")}} WHERE amount > 10\n",
            mark("report")
        ),
    );
    put(
        "definitions/unused.sqlx",
        format!(
            "{}config {{ type: \"table\" }}\nSELECT id FROM ${{ref(\"orders\")}}\n",
            mark("unused")
        ),
    );
    files
}

fn options(include_generated: bool) -> ReduceOptions {
    ReduceOptions {
        source_columns: json!({"p.raw.orders": {"columns": {"id": "INT64", "amount": "INT64", "status": "STRING"}}})
            .as_object()
            .unwrap()
            .clone(),
        max_seconds: 120.0,
        include_generated,
        ..ReduceOptions::default()
    }
}

fn reduce(files: BTreeMap<String, String>, options: &ReduceOptions) -> ProjectReduction {
    let result = reduce_files(files, &["report".to_string()], options).unwrap();
    assert!(result.verified, "{}", result.to_json());
    result
}

fn actions(result: &ProjectReduction) -> BTreeMap<String, String> {
    result
        .files
        .iter()
        .map(|f| (f.path.clone(), f.action.clone()))
        .collect()
}

#[test]
fn an_unneeded_generated_file_is_not_deleted_unless_asked() {
    let kept = reduce(project(&["unused"]), &options(false));
    assert!(!actions(&kept).contains_key("definitions/unused.sqlx"));
    assert!(kept.removed.iter().all(|r| r["model"] != "p.d.unused"));
    // its upstream stays too
    assert!(kept.fixed.iter().any(|f| f["model"] == "p.d.unused"));
    let entry = &kept.generated[0];
    assert_eq!(entry["file"], "definitions/unused.sqlx");
    assert_eq!(entry["spec"], "specs/shop.yaml");
    assert_eq!(entry["action"], "p.d.unused");
    assert_eq!(entry["edited"], false);
    let json = kept.to_json();
    assert_eq!(json["generated"][0]["spec"], "specs/shop.yaml");
    let fixed = json["fixed"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["model"] == "p.d.unused")
        .unwrap();
    assert_eq!(fixed["generated_from"], "specs/shop.yaml");

    let asked = reduce(project(&["unused"]), &options(true));
    assert_eq!(actions(&asked)["definitions/unused.sqlx"], "delete");
    assert_eq!(asked.generated[0]["edited"], true);
    let removed = asked.to_json()["removed"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["model"] == "p.d.unused")
        .cloned()
        .unwrap();
    assert_eq!(removed["generated_from"], "specs/shop.yaml");
}

#[test]
fn a_generated_file_is_never_rewritten_or_folded_unless_asked() {
    let files = project(&["stage", "report"]);
    let default = reduce(files.clone(), &options(false));
    let edited: Vec<&String> = default.files.iter().map(|f| &f.path).collect();
    for path in ["definitions/stage.sqlx", "definitions/report.sqlx"] {
        assert!(!edited.iter().any(|p| *p == path), "{path} was edited");
    }
    // the hand-written file the reduction may drop still goes
    assert_eq!(actions(&default)["definitions/unused.sqlx"], "delete");
    assert_eq!(default.generated.len(), 2);
    assert!(default.generated.iter().all(|g| g["edited"] == false));

    let asked = reduce(files, &options(true));
    let acted = actions(&asked);
    assert_eq!(acted["definitions/stage.sqlx"], "delete");
    assert!(acted.contains_key("definitions/report.sqlx"));
    assert!(asked.generated.iter().any(|g| g["edited"] == true));
}

#[test]
fn a_custom_marker_decides_what_is_generated() {
    let mut files = project(&[]);
    files.insert(
        "definitions/unused.sqlx".into(),
        "// emitted by gen from specs/x.json\nconfig { type: \"table\" }\nSELECT id FROM ${ref(\"orders\")}\n"
            .into(),
    );
    // not generated by the default marker
    let plain = reduce(files.clone(), &options(false));
    assert_eq!(actions(&plain)["definitions/unused.sqlx"], "delete");
    let custom = reduce(
        files,
        &ReduceOptions {
            generated_marker: Some("// emitted by gen from {spec}".into()),
            ..options(false)
        },
    );
    assert!(!actions(&custom).contains_key("definitions/unused.sqlx"));
    assert_eq!(custom.generated[0]["spec"], "specs/x.json");
}

fn consolidation_pipeline(generated: bool) -> Pipeline {
    let mut files = BTreeMap::new();
    files.insert(
        "workflow_settings.yaml".to_string(),
        "defaultProject: p\ndefaultDataset: d\n".to_string(),
    );
    files.insert(
        "definitions/a.sqlx".to_string(),
        "config { type: \"view\" }\nSELECT id FROM `p.raw.orders`\n".to_string(),
    );
    files.insert(
        "definitions/b.sqlx".to_string(),
        format!(
            "{}config {{ type: \"table\" }}\nSELECT id FROM ${{ref(\"a\")}} WHERE id > 1\n",
            if generated { HEADER } else { "" }
        ),
    );
    load_from_files(&files, None).unwrap()
}

#[test]
fn consolidation_refuses_a_generated_table_unless_asked() {
    let p = consolidation_pipeline(true);
    assert_eq!(p.generated_files.len(), 1);
    assert_eq!(p.generated_files[0].action.as_deref(), Some("p.d.b"));
    let refused =
        consolidate_tables(&p, &["a".into()], "b", &ConsolidateOptions::default()).unwrap_err();
    assert!(refused.generated);
    assert!(refused.message.contains("specs/shop.yaml"), "{refused}");
    // the same refusal when the generated table is a folded member
    let member =
        consolidate_tables(&p, &["b".into()], "a", &ConsolidateOptions::default()).unwrap_err();
    assert!(member.generated);

    let asked = consolidate_tables(
        &p,
        &["a".into()],
        "b",
        &ConsolidateOptions {
            include_generated: true,
            ..ConsolidateOptions::default()
        },
    );
    assert!(!asked.err().is_some_and(|e| e.generated));

    // an ordinary project folds as before
    let plain = consolidation_pipeline(false);
    assert!(plain.generated_files.is_empty());
    let result = consolidate_tables(&plain, &["a".into()], "b", &ConsolidateOptions::default());
    assert!(!result.err().is_some_and(|e| e.generated));
}

#[test]
fn a_generated_entry_serializes_with_its_typed_fields() {
    let entry = GeneratedFile {
        file: "definitions/x.sqlx".into(),
        spec: None,
        action: None,
        reasons: vec![kumosql_pipeline::generated_files::GeneratedReason::NameCollision],
        conflicts_with: Some("definitions/y.sqlx".into()),
    };
    let json = serde_json::to_value(&entry).unwrap();
    assert_eq!(json["reasons"][0], "name_collision");
    assert_eq!(json["conflicts_with"], "definitions/y.sqlx");
}
