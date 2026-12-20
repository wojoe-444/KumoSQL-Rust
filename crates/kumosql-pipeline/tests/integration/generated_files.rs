//! Generated files: the header marker, the spec it names, the action each file defines and the
//! typed reason for each file that is not a live, configured action. Synthetic, offline.

use std::collections::BTreeMap;

use kumosql_pipeline::actions::action_records;
use kumosql_pipeline::generated_files::GeneratedReason;
use kumosql_pipeline::loader::{load_from_files_with, LoadOptions};

fn load(files: &[(&str, &str)], marker: Option<&str>) -> kumosql_pipeline::Pipeline {
    let files: BTreeMap<String, String> = files
        .iter()
        .map(|(p, t)| (p.to_string(), t.to_string()))
        .collect();
    let options = LoadOptions {
        generated_marker: marker.map(str::to_string),
        ..LoadOptions::default()
    };
    load_from_files_with(&files, &options).unwrap()
}

const SETTINGS: (&str, &str) = (
    "workflow_settings.yaml",
    "defaultProject: acme\ndefaultDataset: core\n",
);

#[test]
fn a_generated_file_has_its_spec_and_action_key() {
    let p = load(
        &[
            SETTINGS,
            (
                "definitions/fct_sales.sqlx",
                "-- Generated from specs\\sales.yaml. Do not edit.\nconfig { type: \"table\", schema: \"marts\" }\nSELECT 1 AS id\n",
            ),
            (
                "definitions/by_hand.sqlx",
                "config { type: \"table\", schema: \"marts\" }\nSELECT 2 AS id\n",
            ),
        ],
        None,
    );
    assert_eq!(p.generated_files.len(), 1);
    let file = &p.generated_files[0];
    assert_eq!(file.file, "definitions/fct_sales.sqlx");
    assert_eq!(file.spec.as_deref(), Some("specs/sales.yaml"));
    assert_eq!(file.action.as_deref(), Some("acme.marts.fct_sales"));
    assert!(file.reasons.is_empty());
    let report = action_records(&p);
    assert_eq!(report.generated_files, p.generated_files);
}

#[test]
fn a_custom_marker_replaces_the_default() {
    let files = [
        SETTINGS,
        (
            "definitions/a.sqlx",
            "// built by gen from specs/a.yaml\nconfig { type: \"view\" }\nSELECT 1 AS id\n",
        ),
        (
            "definitions/b.sqlx",
            "-- Generated from specs/b.yaml. Do not edit.\nconfig { type: \"view\" }\nSELECT 1 AS id\n",
        ),
    ];
    let custom = load(&files, Some("// built by gen from {spec}"));
    let found: Vec<_> = custom
        .generated_files
        .iter()
        .map(|g| g.file.as_str())
        .collect();
    assert_eq!(found, ["definitions/a.sqlx"]);
    assert_eq!(
        custom.generated_files[0].spec.as_deref(),
        Some("specs/a.yaml")
    );
    // an empty marker turns detection off
    assert!(load(&files, Some("")).generated_files.is_empty());
}

#[test]
fn each_unmatched_file_has_a_typed_reason() {
    let header = "-- Generated from specs/x.yaml. Do not edit.\n";
    let p = load(
        &[
            SETTINGS,
            (
                "definitions/off.sqlx",
                &format!("{header}config {{ type: \"table\", disabled: true }}\nSELECT 1 AS id\n"),
            ),
            (
                "definitions/bare.sqlx",
                &format!("{header}SELECT 1 AS id\n"),
            ),
            (
                "definitions/one/dup.sqlx",
                &format!("{header}config {{ type: \"table\", name: \"dup\" }}\nSELECT 1 AS id\n"),
            ),
            (
                "definitions/two/dup.sqlx",
                "config { type: \"table\", name: \"dup\" }\nSELECT 2 AS id\n",
            ),
            (
                "definitions/outside.sqlx",
                "-- Generated from ../elsewhere/spec.yaml. Do not edit.\nconfig { type: \"view\" }\nSELECT 1 AS id\n",
            ),
            (
                "definitions/absolute.sqlx",
                "-- Generated from /srv/gen/spec.yaml. Do not edit.\nconfig { type: \"view\" }\nSELECT 1 AS id\n",
            ),
            (
                "definitions/nameless.sqlx",
                "-- Generated from . Do not edit.\nconfig { type: \"view\" }\nSELECT 1 AS id\n",
            ),
            (
                "definitions/broken.sqlx",
                &format!("{header}config {{ type: \"table\"\nSELECT 1 AS id\n"),
            ),
            (
                "scratch/loose.sqlx",
                &format!("{header}config {{ type: \"table\" }}\nSELECT 1 AS id\n"),
            ),
            (
                "vendor/pkg/workflow_settings.yaml",
                "defaultProject: other\n",
            ),
            (
                "vendor/pkg/definitions/inner.sqlx",
                &format!("{header}config {{ type: \"table\" }}\nSELECT 1 AS id\n"),
            ),
        ],
        None,
    );
    let by_file: BTreeMap<&str, &kumosql_pipeline::generated_files::GeneratedFile> = p
        .generated_files
        .iter()
        .map(|g| (g.file.as_str(), g))
        .collect();
    let reasons = |file: &str| by_file[file].reasons.clone();
    assert_eq!(
        reasons("definitions/off.sqlx"),
        [GeneratedReason::DisabledAction]
    );
    assert_eq!(
        by_file["definitions/off.sqlx"].action.as_deref(),
        Some("acme.core.off")
    );
    assert_eq!(
        reasons("definitions/bare.sqlx"),
        [GeneratedReason::NoConfigBlock]
    );
    assert_eq!(
        reasons("definitions/one/dup.sqlx"),
        [GeneratedReason::NameCollision]
    );
    assert_eq!(by_file["definitions/one/dup.sqlx"].action, None);
    assert_eq!(
        by_file["definitions/one/dup.sqlx"]
            .conflicts_with
            .as_deref(),
        Some("definitions/two/dup.sqlx")
    );
    assert_eq!(
        reasons("definitions/outside.sqlx"),
        [GeneratedReason::SpecOutsideProject]
    );
    assert_eq!(by_file["definitions/outside.sqlx"].spec, None);
    assert_eq!(
        reasons("definitions/absolute.sqlx"),
        [GeneratedReason::SpecOutsideProject]
    );
    assert_eq!(
        reasons("definitions/nameless.sqlx"),
        [GeneratedReason::SpecNotNamed]
    );
    assert_eq!(
        reasons("definitions/broken.sqlx"),
        [GeneratedReason::UnreadableFile]
    );
    assert_eq!(by_file["definitions/broken.sqlx"].action, None);
    assert_eq!(
        reasons("scratch/loose.sqlx"),
        [GeneratedReason::OutsideDefinitions]
    );
    assert_eq!(
        reasons("vendor/pkg/definitions/inner.sqlx"),
        [GeneratedReason::InNestedProject]
    );
    // every file without an action has a reason
    for file in &p.generated_files {
        assert!(
            file.action.is_some() || !file.reasons.is_empty(),
            "{}",
            file.file
        );
    }
    // a path outside the project is never echoed
    let json = serde_json::to_string(&p.generated_files).unwrap();
    assert!(!json.contains("elsewhere") && !json.contains("/srv/gen"));
}

fn long_config(lines: usize) -> String {
    let mut text = String::from("config {\n  type: \"table\",\n  schema: \"marts\",\n");
    for n in 0..lines {
        text.push_str(&format!("  // note {n}\n"));
    }
    text.push_str("}\n");
    text
}

#[test]
fn a_marker_after_a_long_config_block_is_recorded() {
    let sqlx = format!(
        "{}-- Generated from specs/sales.yaml. Do not edit.\nSELECT 1 AS id\n",
        long_config(35)
    );
    let p = load(&[SETTINGS, ("definitions/fct_sales.sqlx", &sqlx)], None);
    assert_eq!(p.generated_files.len(), 1, "{:?}", p.generated_files);
    let file = &p.generated_files[0];
    assert_eq!(file.spec.as_deref(), Some("specs/sales.yaml"));
    assert_eq!(file.action.as_deref(), Some("acme.marts.fct_sales"));
    assert!(file.reasons.is_empty());
}

#[test]
fn a_marker_beyond_the_header_is_not_recorded_unless_the_header_is_widened() {
    let sqlx = format!(
        "{}{}-- Generated from specs/sales.yaml. Do not edit.\nSELECT 1 AS id\n",
        long_config(35),
        "-- note\n".repeat(60)
    );
    let files: BTreeMap<String, String> = [SETTINGS, ("definitions/fct_sales.sqlx", &sqlx)]
        .iter()
        .map(|(p, t)| (p.to_string(), t.to_string()))
        .collect();
    let load_with = |lines: Option<usize>| {
        load_from_files_with(
            &files,
            &LoadOptions {
                generated_header_lines: lines,
                ..LoadOptions::default()
            },
        )
        .unwrap()
    };
    assert!(load_with(None).generated_files.is_empty());
    assert!(load_with(Some(60)).generated_files.is_empty());
    assert_eq!(load_with(Some(61)).generated_files.len(), 1);
    // a request beyond the limit is clamped, never unbounded
    let limit = kumosql_pipeline::generated_files::MAX_HEADER_LINES;
    assert_eq!(load_with(Some(limit * 10)).generated_files.len(), 1);
}
