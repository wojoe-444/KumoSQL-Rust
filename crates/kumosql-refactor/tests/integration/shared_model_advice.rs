//! Shared models follow the project's conventions, reuse an existing model when one holds the
//! same query, and say whether a view or a table fits. All names are invented.

use std::collections::BTreeMap;

use kumosql_pipeline::conventions::Conventions;
use kumosql_pipeline::load_from_files;
use kumosql_prover::EquivalenceResult;
use kumosql_refactor::shared_models::{
    extract_shared_model, repeated_ctes, ExtractOptions, SharedModelPatch,
};
use serde_json::Value;

const SETTINGS: &str = "defaultProject: p\ndefaultDataset: d\n";
const ORDERS: &str =
    "config { type: \"declaration\", database: \"p\", schema: \"raw\", name: \"orders\" }\n";

fn project(extra: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    files.insert("workflow_settings.yaml".to_string(), SETTINGS.to_string());
    files.insert("definitions/orders.sqlx".to_string(), ORDERS.to_string());
    for (path, text) in extra {
        files.insert((*path).to_string(), (*text).to_string());
    }
    files
}

const CONVENTIONS: &str = "name_prefix: int_\nnaming_pattern: \"^int_[a-z0-9_]+$\"\nrequired_tags: [shared]\nrequire_description: true\nschemas: { int_: analytics_int }\n";

fn layered_project() -> BTreeMap<String, String> {
    project(&[
        (
            "definitions/mart_totals.sqlx",
            "config { type: \"table\", schema: \"analytics_mart\", tags: [\"reporting\"], description: \"Paid order totals.\" }\nWITH base AS (\n  SELECT id, amount, status FROM ${ref(\"raw\", \"orders\")} WHERE status = 'paid' AND amount > 0\n)\nSELECT id, amount FROM base\n",
        ),
        (
            "definitions/mart_large.sqlx",
            "config { type: \"table\", schema: \"analytics_mart\", tags: [\"reporting\"], description: \"Large paid orders.\" }\nWITH base AS (\n  SELECT id, amount, status FROM ${ref(\"raw\", \"orders\")} WHERE status = 'paid' AND amount > 0\n)\nSELECT id FROM base WHERE amount > 10\n",
        ),
    ])
}

fn patch_for(
    files: &BTreeMap<String, String>,
    options: &ExtractOptions<'_>,
    sites: usize,
) -> SharedModelPatch {
    let pipeline = load_from_files(files, None).unwrap();
    let groups = repeated_ctes(&pipeline, files, 3);
    let group = groups
        .iter()
        .find(|g| g.sites.len() == sites)
        .expect("a repeated WITH table");
    let options = ExtractOptions {
        pipeline: Some(&pipeline),
        min_nodes: Some(3),
        name: options.name.clone(),
        kind: options.kind.clone(),
        conventions: options.conventions,
        prove: options.prove,
        ..ExtractOptions::default()
    };
    extract_shared_model(files, &group.id, &options).unwrap()
}

#[test]
fn the_generated_config_passes_the_convention_file_and_the_project_checks() {
    let conventions = Conventions::parse(CONVENTIONS).unwrap();
    let files = layered_project();
    let patch = patch_for(
        &files,
        &ExtractOptions {
            conventions: Some(&conventions),
            ..ExtractOptions::default()
        },
        2,
    );
    // a descriptive name from the source table and the role, with the prefix
    assert_eq!(patch.name, "int_orders_filtered");
    assert_eq!(patch.advice.name.basis, "descriptive");
    assert_eq!(patch.advice.name.source_table.as_deref(), Some("orders"));
    assert_eq!(patch.advice.name.role, "filtered");
    let text = &patch.files["definitions/int_orders_filtered.sqlx"];
    assert!(text.contains("schema: \"analytics_int\""), "{text}");
    assert!(text.contains("tags: [\"reporting\", \"shared\"]"), "{text}");
    assert!(
        text.contains("description: \"Shared query over orders (filtered), read by 2 models."),
        "{text}"
    );
    assert!(text.contains("nonNull: [\"amount\", \"status\"]"), "{text}");
    // two-part refs, as the consumers write them
    let a = &patch.files["definitions/mart_totals.sqlx"];
    assert!(
        a.contains("${ref(\"analytics_int\", \"int_orders_filtered\")}"),
        "{a}"
    );
    // the rules hold on the loaded patch
    let lint = &patch.advice.lint;
    assert!(lint.conventions_applied);
    assert!(lint.passed(), "{:?}", patch.to_json()["lint"]);
    assert!(lint.violations.is_empty() && lint.new_findings.is_empty());
    // and the patch itself is still proved
    assert_eq!(patch.verdict(), "proven", "{}", patch.to_json());
}

#[test]
fn a_name_that_breaks_the_convention_file_is_reported() {
    let conventions = Conventions::parse(CONVENTIONS).unwrap();
    let files = layered_project();
    let patch = patch_for(
        &files,
        &ExtractOptions {
            name: Some("Paid".into()),
            conventions: Some(&conventions),
            ..ExtractOptions::default()
        },
        2,
    );
    assert!(!patch.advice.lint.passed());
    let rules: Vec<&str> = patch
        .advice
        .lint
        .violations
        .iter()
        .map(|v| v.rule.as_str())
        .collect();
    assert!(rules.contains(&"naming_pattern"), "{rules:?}");
    assert!(
        rules.contains(&"schema_for_prefix") || rules.len() == 1,
        "{rules:?}"
    );
}

#[test]
fn a_project_without_a_convention_file_keeps_the_bare_config_names() {
    let files = project(&[
        (
            "definitions/a.sqlx",
            "config { type: \"table\" }\nWITH paid AS (\n  SELECT id, amount FROM ${ref(\"orders\")} WHERE amount IS NOT NULL\n)\nSELECT id FROM paid\n",
        ),
        (
            "definitions/b.sqlx",
            "config { type: \"table\" }\nWITH paid AS (\n  SELECT id, amount FROM ${ref(\"orders\")} WHERE amount IS NOT NULL\n)\nSELECT amount FROM paid\n",
        ),
    ]);
    let patch = patch_for(&files, &ExtractOptions::default(), 2);
    assert_eq!(patch.name, "paid");
    assert_eq!(patch.advice.name.basis, "cte_name");
    assert!(!patch.advice.lint.conventions_applied);
    assert!(patch.advice.lint.passed());
    let text = &patch.files["definitions/paid.sqlx"];
    assert!(text.contains("nonNull: [\"amount\"]"), "{text}");
    assert!(!text.contains("schema:"), "{text}");
}

#[test]
fn a_generic_cte_name_gets_a_descriptive_name() {
    let files = project(&[
        (
            "definitions/a.sqlx",
            "config { type: \"table\" }\nWITH misses AS (\n  SELECT status, COUNT(*) AS n FROM ${ref(\"orders\")} GROUP BY status\n)\nSELECT status FROM misses\n",
        ),
        (
            "definitions/b.sqlx",
            "config { type: \"table\" }\nWITH misses AS (\n  SELECT status, COUNT(*) AS n FROM ${ref(\"orders\")} GROUP BY status\n)\nSELECT n FROM misses\n",
        ),
    ]);
    let patch = patch_for(&files, &ExtractOptions::default(), 2);
    assert_eq!(patch.name, "orders_aggregated");
    // the new name cannot collide with an existing model
    assert!(patch.advice.name.to_json(&patch.name)["collision_suffix"] == Value::Bool(false));
    // its grain is derived from the GROUP BY
    assert_eq!(patch.advice.config.unique_key, ["status"]);
    assert!(patch.files["definitions/orders_aggregated.sqlx"].contains("uniqueKey: [\"status\"]"));
}

fn reuse_project(existing: &str) -> BTreeMap<String, String> {
    project(&[
        (
            "definitions/a.sqlx",
            "config { type: \"table\" }\nWITH paid AS (\n  SELECT id, amount FROM ${ref(\"orders\")} WHERE status = 'paid'\n)\nSELECT id FROM paid\n",
        ),
        (
            "definitions/b.sqlx",
            "config { type: \"table\" }\nWITH paid AS (\n  SELECT id, amount FROM ${ref(\"orders\")} WHERE status = 'paid'\n)\nSELECT amount FROM paid WHERE amount > 5\n",
        ),
        ("definitions/paid_orders.sqlx", existing),
    ])
}

#[test]
fn an_existing_equivalent_model_is_proposed_for_reuse_with_every_consumer_proved() {
    let files = reuse_project(
        "config { type: \"view\" }\nSELECT id, amount FROM ${ref(\"orders\")} WHERE 'paid' = status\n",
    );
    let patch = patch_for(&files, &ExtractOptions::default(), 2);
    let reuse = patch.advice.reuse.as_ref().expect("a reuse proposal");
    assert!(reuse.proposed, "{}", patch.to_json()["reuse"]);
    assert!(reuse.model.ends_with("paid_orders"), "{}", reuse.model);
    assert_eq!(reuse.verdict, "proven");
    // every consumer is checked and proved against the existing model
    let edited: Vec<_> = reuse.checks.iter().filter(|c| c.role == "edited").collect();
    assert_eq!(edited.len(), 2);
    assert!(edited.iter().all(|c| c.label == "proven"), "{edited:?}");
    assert!(reuse.files["definitions/a.sqlx"].contains("${ref(\"paid_orders\")}"));
    assert!(!reuse.files.contains_key("definitions/paid_orders.sqlx"));
    assert!(patch.advice.reuse_candidates_checked >= 1);
}

#[test]
fn a_model_with_other_rows_is_not_proposed() {
    let files = reuse_project(
        "config { type: \"view\" }\nSELECT id, amount FROM ${ref(\"orders\")} WHERE status = 'refunded'\n",
    );
    let patch = patch_for(&files, &ExtractOptions::default(), 2);
    let proposed = patch.advice.reuse.as_ref().is_some_and(|r| r.proposed);
    assert!(!proposed, "{}", patch.to_json()["reuse"]);
    // the extraction patch is still offered
    assert_eq!(patch.verdict(), "proven");
}

#[test]
fn an_unproven_consumer_means_no_reuse_proposal_and_a_reason() {
    let files = reuse_project(
        "config { type: \"view\" }\nSELECT id, amount FROM ${ref(\"orders\")} WHERE status = 'paid'\n",
    );
    let nothing = |_: &str, _: &str| EquivalenceResult::unsupported("not for this test");
    let patch = patch_for(
        &files,
        &ExtractOptions {
            prove: Some(&nothing),
            ..ExtractOptions::default()
        },
        2,
    );
    let reuse = patch
        .advice
        .reuse
        .as_ref()
        .expect("the candidate is reported");
    assert!(!reuse.proposed);
    assert!(reuse.reason.contains("not proved"), "{}", reuse.reason);
    assert!(reuse.files.is_empty() && reuse.diff.is_empty());
}

#[test]
fn a_model_that_reads_a_consumer_is_never_a_reuse_candidate() {
    let files = reuse_project(
        "config { type: \"view\" }\nSELECT id, amount FROM ${ref(\"a\")} WHERE amount > 0\n",
    );
    let patch = patch_for(&files, &ExtractOptions::default(), 2);
    assert!(patch.advice.reuse.is_none(), "{}", patch.to_json()["reuse"]);
    assert_eq!(patch.advice.reuse_candidates_checked, 0);
}

fn aggregate_project(tags_a: &str, tags_b: &str) -> BTreeMap<String, String> {
    project(&[
        (
            "definitions/a.sqlx",
            &format!("config {{ type: \"table\"{tags_a} }}\nWITH totals AS (\n  SELECT status, SUM(amount) AS total FROM ${{ref(\"orders\")}} GROUP BY status\n)\nSELECT status FROM totals\n"),
        ),
        (
            "definitions/b.sqlx",
            &format!("config {{ type: \"table\"{tags_b} }}\nWITH totals AS (\n  SELECT status, SUM(amount) AS total FROM ${{ref(\"orders\")}} GROUP BY status\n)\nSELECT total FROM totals\n"),
        ),
    ])
}

#[test]
fn heavy_work_read_by_several_models_is_advised_as_a_table_with_evidence() {
    let files = aggregate_project("", "");
    let patch = patch_for(&files, &ExtractOptions::default(), 2);
    let m = &patch.advice.materialization;
    assert_eq!(m.recommended, "table");
    assert_eq!(m.readers, 2);
    assert_eq!(m.operations, ["aggregation"]);
    // with no kind asked for, the patch follows the advice
    assert_eq!(patch.kind, "table");
    let json = patch.to_json();
    assert_eq!(json["materialization"]["recommended"], "table");
    assert_eq!(json["materialization"]["evidence"]["readers"], 2);
    assert!(json["materialization"]["reasons"][0]
        .as_str()
        .unwrap()
        .contains("2 models read it"));
    // an explicit kind is kept, and the disagreement is shown
    let view = patch_for(
        &files,
        &ExtractOptions {
            kind: Some("view".into()),
            ..ExtractOptions::default()
        },
        2,
    );
    assert_eq!(view.kind, "view");
    assert_eq!(view.to_json()["materialization"]["matches_choice"], false);
}

#[test]
fn readers_on_different_cadences_get_a_view() {
    let files = aggregate_project(", tags: [\"daily\"]", ", tags: [\"hourly\"]");
    let patch = patch_for(&files, &ExtractOptions::default(), 2);
    let m = &patch.advice.materialization;
    assert_eq!(m.recommended, "view");
    assert_eq!(m.cadences, ["daily", "hourly"]);
    assert!(m.reasons.iter().any(|r| r.contains("different cadences")));
    assert_eq!(patch.kind, "view");
}

#[test]
fn a_cheap_filter_is_advised_as_a_view() {
    let files = reuse_project("config { type: \"view\" }\nSELECT id FROM ${ref(\"orders\")}\n");
    let patch = patch_for(&files, &ExtractOptions::default(), 2);
    assert_eq!(patch.advice.materialization.recommended, "view");
    assert!(patch.advice.materialization.reasons[0].contains("cheap to recompute"));
}
