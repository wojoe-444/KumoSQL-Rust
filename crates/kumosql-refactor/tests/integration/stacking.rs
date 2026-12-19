//! Stacked transformations, excluded and pinned moves, and re-proving an edited state. Synthetic
//! projects with invented names, offline.

use std::collections::BTreeMap;

use kumosql_refactor::project_reduction::stack::{apply_plan, parse_plan};
use kumosql_refactor::project_reduction::verify::verify_states;
use kumosql_refactor::project_reduction::{reduce_files, ReduceOptions};
use kumosql_refactor::table_minimizer::move_id;
use serde_json::json;

pub fn project() -> BTreeMap<String, String> {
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
        "definitions/stg_orders.sqlx",
        "config { type: \"view\" }\nSELECT id, amount, status FROM ${ref(\"orders\")} WHERE status = 'paid'\n",
    );
    put(
        "definitions/mart_totals.sqlx",
        "config { type: \"table\" }\nWITH base AS (\n  SELECT id, amount FROM ${ref(\"stg_orders\")} WHERE amount > 0\n)\nSELECT id, amount FROM base\n",
    );
    put(
        "definitions/mart_large.sqlx",
        "config { type: \"table\" }\nWITH base AS (\n  SELECT id, amount FROM ${ref(\"stg_orders\")} WHERE amount > 0\n)\nSELECT id FROM base WHERE amount > 10\n",
    );
    put(
        "definitions/unused_report.sqlx",
        "config { type: \"view\" }\nSELECT id FROM ${ref(\"orders\")}\n",
    );
    files
}

fn options() -> ReduceOptions {
    ReduceOptions {
        max_seconds: 600.0,
        ..ReduceOptions::default()
    }
}

fn keep() -> Vec<String> {
    vec!["mart_totals".to_string(), "mart_large".to_string()]
}

fn patched(
    files: &BTreeMap<String, String>,
    reduction: &kumosql_refactor::project_reduction::ProjectReduction,
) -> BTreeMap<String, String> {
    let mut out = files.clone();
    for change in &reduction.files {
        if change.action == "delete" {
            out.remove(&change.path);
        } else {
            out.insert(change.path.clone(), change.after.clone());
        }
    }
    out
}

fn labels(
    verification: &kumosql_refactor::project_reduction::verify::Verification,
) -> BTreeMap<String, String> {
    verification
        .outputs
        .iter()
        .filter(|o| o.role == "kept")
        .map(|o| (o.model.clone(), o.label.to_string()))
        .collect()
}

#[test]
fn every_move_has_a_stable_id_that_names_its_text() {
    let first = reduce_files(project(), &keep(), &options()).unwrap();
    let second = reduce_files(project(), &keep(), &options()).unwrap();
    assert_eq!(first.move_ids, second.move_ids);
    assert_eq!(first.move_ids.len(), first.moves.len());
    for (detail, text) in first.move_ids.iter().zip(&first.moves) {
        assert_eq!(detail["move"], text.as_str());
        assert_eq!(detail["id"], move_id(text).as_str());
    }
    let id = first.move_ids[0]["id"].as_str().unwrap();
    assert!(id.starts_with("m-") && id.len() == 12, "{id}");
    // and the output carries them
    assert_eq!(first.to_json()["move_details"], json!(first.move_ids));
}

#[test]
fn excluding_a_move_gives_a_reverified_patch_without_it() {
    let base = reduce_files(project(), &keep(), &options()).unwrap();
    let fold = base.move_ids[0]["id"].as_str().unwrap().to_string();
    assert!(base
        .files
        .iter()
        .any(|f| f.path.ends_with("stg_orders.sqlx") && f.action == "delete"));

    let options = ReduceOptions {
        exclude_moves: vec![fold.clone()],
        ..options()
    };
    let reduction = reduce_files(project(), &keep(), &options).unwrap();
    assert!(reduction.verified, "{:?}", reduction.notes);
    assert_ne!(reduction.verdict(), "unknown");
    assert!(
        reduction.move_ids.iter().all(|m| m["id"] != fold.as_str()),
        "{:?}",
        reduction.moves
    );
    // the intermediate was not folded, so it is still there
    assert!(!reduction
        .files
        .iter()
        .any(|f| f.path.ends_with("stg_orders.sqlx")));
    assert_eq!(reduction.excluded_moves[0]["id"], fold.as_str());
    assert_eq!(reduction.excluded_moves[0]["status"], "excluded");
    assert_eq!(reduction.excluded_moves[0]["move"], base.moves[0].as_str());
    // the patch still re-proves against the original, in a separate check
    let head = patched(&project(), &reduction);
    let again = verify_states(project(), head, &keep(), &ReduceOptions::default()).unwrap();
    assert_ne!(again.verdict(), "unknown", "{:?}", again.outputs);
}

#[test]
fn an_exclusion_by_text_and_an_unknown_id_are_reported() {
    let base = reduce_files(project(), &keep(), &options()).unwrap();
    let options = ReduceOptions {
        exclude_moves: vec![base.moves[0].clone(), "m-0123456789".into()],
        ..options()
    };
    let reduction = reduce_files(project(), &keep(), &options).unwrap();
    assert!(reduction.verified);
    let status: BTreeMap<String, String> = reduction
        .excluded_moves
        .iter()
        .map(|e| {
            (
                e["id"].as_str().unwrap().into(),
                e["status"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(status[move_id(&base.moves[0]).as_str()], "excluded");
    assert_eq!(status["m-0123456789"], "not_found");
}

#[test]
fn a_saved_search_state_is_refused_when_the_exclusions_differ() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state.json");
    let first = ReduceOptions {
        resume: Some(state.clone()),
        ..options()
    };
    reduce_files(project(), &keep(), &first).unwrap();
    let second = ReduceOptions {
        resume: Some(state),
        exclude_moves: vec!["m-0123456789".into()],
        ..options()
    };
    // the search refuses a state that belongs to other options and the reduction falls back to
    // the plain deletions: it still verifies, and says why it did not rewrite
    let reduction = reduce_files(project(), &keep(), &second).unwrap();
    assert!(
        reduction
            .notes
            .iter()
            .any(|n| n.contains("saved search state")),
        "{:?}",
        reduction.notes
    );
}

#[test]
fn a_pinned_action_stays_as_written() {
    let options = ReduceOptions {
        pin: vec!["stg_orders".into()],
        ..options()
    };
    let reduction = reduce_files(project(), &keep(), &options).unwrap();
    assert!(reduction.verified, "{:?}", reduction.notes);
    assert!(!reduction
        .files
        .iter()
        .any(|f| f.path.ends_with("stg_orders.sqlx")));
    assert_eq!(reduction.pinned, vec!["p.d.stg_orders".to_string()]);
    assert!(reduction
        .fixed
        .iter()
        .any(|f| f["model"] == "p.d.stg_orders" && f["why"].as_str().unwrap().contains("pinned")));
    let bad = ReduceOptions {
        pin: vec!["no_such_action".into()],
        ..self::options()
    };
    let error = reduce_files(project(), &keep(), &bad).unwrap_err();
    assert!(error.0.contains("--pin"), "{error}");
}

#[test]
fn verify_proves_a_reduction_patch_and_a_hand_edit_that_means_the_same() {
    let files = project();
    let reduction = reduce_files(files.clone(), &keep(), &options()).unwrap();
    let head = patched(&files, &reduction);
    let verification =
        verify_states(files.clone(), head, &keep(), &ReduceOptions::default()).unwrap();
    assert_ne!(
        verification.verdict(),
        "unknown",
        "{:?}",
        verification.outputs
    );
    let kept = labels(&verification);
    assert_ne!(kept["p.d.mart_totals"], "unknown");
    assert_ne!(kept["p.d.mart_large"], "unknown");

    // a hand edit: the same filter written the other way round
    let mut edited = files.clone();
    edited.insert(
        "definitions/stg_orders.sqlx".into(),
        "config { type: \"view\" }\nSELECT id, amount, status FROM ${ref(\"orders\")} WHERE 'paid' = status\n".into(),
    );
    let verification = verify_states(files, edited, &keep(), &ReduceOptions::default()).unwrap();
    assert_ne!(
        verification.verdict(),
        "unknown",
        "{:?}",
        verification.outputs
    );
}

#[test]
fn verify_reports_a_verdict_per_output_for_a_hand_edit_that_changes_one() {
    let files = project();
    let mut edited = files.clone();
    edited.insert(
        "definitions/mart_large.sqlx".into(),
        "config { type: \"table\" }\nWITH base AS (\n  SELECT id, amount FROM ${ref(\"stg_orders\")} WHERE amount > 0\n)\nSELECT id FROM base WHERE amount > 11\n".into(),
    );
    let verification = verify_states(files, edited, &keep(), &ReduceOptions::default()).unwrap();
    let kept = labels(&verification);
    assert_eq!(kept["p.d.mart_large"], "unknown");
    assert_eq!(kept["p.d.mart_totals"], "unchanged");
    assert_eq!(verification.verdict(), "unknown");
    assert!(!verification.verified());
    assert_eq!(verification.files.len(), 1);
    assert!(verification.patch().contains("amount > 11"));
}

#[test]
fn verify_names_an_output_the_head_no_longer_has() {
    let files = project();
    let mut edited = files.clone();
    edited.remove("definitions/mart_large.sqlx");
    let verification = verify_states(files, edited, &keep(), &ReduceOptions::default()).unwrap();
    let kept = labels(&verification);
    assert_eq!(kept["p.d.mart_large"], "missing");
    assert_eq!(verification.verdict(), "unknown");
}

#[test]
fn verify_refuses_to_prove_a_head_that_does_not_load() {
    let files = project();
    let mut edited = files.clone();
    edited.insert(
        "definitions/mart_large.sqlx".into(),
        "config { type: \"table\"\n".into(),
    );
    let verification = verify_states(files, edited, &keep(), &ReduceOptions::default()).unwrap();
    assert_eq!(verification.verdict(), "unknown");
}

const PLAN_REDUCE_EXTRACT: &str = r#"{
  "keep": ["mart_totals", "mart_large"],
  "steps": [
    {"op": "reduce", "rewrite": false},
    {"op": "extract_shared_model", "group": "all", "min_nodes": 3}
  ]
}"#;

fn extract_options() -> ReduceOptions {
    options()
}

#[test]
fn a_plan_of_reduction_then_extraction_proves_the_final_state_against_the_original() {
    let files = project();
    let plan = parse_plan(PLAN_REDUCE_EXTRACT).unwrap();
    let run = apply_plan(files.clone(), &plan, &[], &extract_options()).unwrap();
    assert_eq!(run.steps.len(), 2);
    assert_eq!(run.steps[0].op, "reduce");
    assert_eq!(run.steps[1].op, "extract_shared_model");
    assert_eq!(run.steps[1].status, "applied", "{:?}", run.steps[1]);
    // the groups the step starts with, each once: no chain of wrappers
    assert_eq!(
        run.steps[1].detail["extracted"].as_array().unwrap().len(),
        1
    );
    assert!(
        run.result
            .keys()
            .any(|p| p.contains("definitions/") && !files.contains_key(p)),
        "a new shared model file"
    );
    assert!(!run.result.contains_key("definitions/unused_report.sqlx"));
    // one final verdict per kept output, each against the original
    let kept = labels(&run.verification);
    assert_eq!(kept.len(), 2, "{:?}", run.verification.outputs);
    assert_ne!(
        kept["p.d.mart_totals"], "unknown",
        "{:?}",
        run.verification.outputs
    );
    assert_ne!(kept["p.d.mart_large"], "unknown");
    assert!(run.verification.verified());
    // the final diff is original -> final, not step by step
    assert!(run.patch().contains("unused_report"));
}

#[test]
fn two_steps_proved_against_their_own_starts_do_not_prove_the_combination() {
    // step 2 edits a kept output by hand (it changes the rows), step 3 extracts a shared model
    // and is proved against the *edited* state. Each reduction or extraction step is fine
    // against its own start, but the final project differs from the original.
    let plan = parse_plan(
        r#"{
          "keep": ["mart_totals", "mart_large"],
          "steps": [
            {"op": "reduce", "rewrite": false},
            {"op": "edit", "files": {"definitions/mart_large.sqlx":
               "config { type: \"table\" }\nWITH base AS (\n  SELECT id, amount FROM ${ref(\"stg_orders\")} WHERE amount > 0\n)\nSELECT id FROM base WHERE amount > 11\n"}},
            {"op": "extract_shared_model", "group": "all", "min_nodes": 3}
          ]
        }"#,
    )
    .unwrap();
    let run = apply_plan(project(), &plan, &[], &options()).unwrap();
    assert!(run.steps[0].step_verdict.as_deref() != Some("unknown"));
    assert_eq!(run.steps[2].status, "applied", "{:?}", run.steps[2]);
    assert!(run.steps[2].step_verdict.as_deref() != Some("unknown"));
    // ... yet the final state is not proven against the original
    let kept = labels(&run.verification);
    assert_eq!(
        kept["p.d.mart_large"], "unknown",
        "{:?}",
        run.verification.outputs
    );
    assert_eq!(run.verification.verdict(), "unknown");
    assert!(!run.verification.verified());
    // and nothing is written for it
    let dir = tempfile::tempdir().unwrap();
    for (path, text) in &project() {
        let target = dir.path().join(path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(target, text).unwrap();
    }
    let error = run.apply(dir.path()).unwrap_err();
    assert!(error.0.contains("nothing was written"), "{error}");
    assert!(dir.path().join("definitions/unused_report.sqlx").exists());
}

#[test]
fn a_proven_plan_is_written_only_when_asked_and_only_into_a_matching_copy() {
    let plan = parse_plan(PLAN_REDUCE_EXTRACT).unwrap();
    let run = apply_plan(project(), &plan, &[], &options()).unwrap();
    assert!(run.verification.verified());
    let dir = tempfile::tempdir().unwrap();
    let write = |files: &BTreeMap<String, String>| {
        for (path, text) in files {
            let target = dir.path().join(path);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(target, text).unwrap();
        }
    };
    // a copy that has since been edited is refused, and nothing changes
    let mut moved = project();
    moved.insert("definitions/mart_large.sqlx".into(), "-- edited\n".into());
    write(&moved);
    assert!(run.apply(dir.path()).is_err());
    assert!(dir.path().join("definitions/unused_report.sqlx").exists());
    // the original copy is updated to the final state
    write(&project());
    run.apply(dir.path()).unwrap();
    assert!(!dir.path().join("definitions/unused_report.sqlx").exists());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("definitions/mart_large.sqlx")).unwrap(),
        run.result["definitions/mart_large.sqlx"]
    );
}

#[test]
fn a_reduction_that_did_not_verify_is_not_applied_and_a_plan_must_be_well_formed() {
    for bad in [
        r#"{"steps": []}"#,
        r#"{"steps": [{"op": "reduce", "surprise": 1}]}"#,
        r#"{"steps": [{"op": "launch"}]}"#,
        r#"{"steps": [{"op": "edit", "files": {"../escape.sqlx": "x"}}]}"#,
        r#"{"steps": [{"op": "extract_shared_model", "group": "all", "kind": "snapshot"}]}"#,
        r#"{"schema": "kumosql/plan/v2", "steps": [{"op": "reduce"}]}"#,
        r#"[1]"#,
    ] {
        let error = parse_plan(bad).unwrap_err();
        assert!(!error.0.is_empty(), "{bad}");
    }
    let plan = parse_plan(r#"{"steps": [{"op": "reduce"}]}"#).unwrap();
    // no keep list at all
    assert!(apply_plan(project(), &plan, &[], &options()).is_err());
    // the keep list may come from the caller
    let run = apply_plan(project(), &plan, &keep(), &options()).unwrap();
    assert!(run.verification.verified());
}

#[test]
fn an_edit_upstream_of_two_outputs_reaches_both_verdicts() {
    let files = project();
    let mut edited = files.clone();
    edited.insert(
        "definitions/stg_orders.sqlx".into(),
        "config { type: \"view\" }\nSELECT id, amount, status FROM ${ref(\"orders\")} WHERE status = 'refunded'\n".into(),
    );
    let verification = verify_states(files, edited, &keep(), &ReduceOptions::default()).unwrap();
    let kept = labels(&verification);
    assert_eq!(
        kept["p.d.mart_totals"], "unknown",
        "{:?}",
        verification.outputs
    );
    assert_eq!(kept["p.d.mart_large"], "unknown");
    assert!(!verification.verified());
}

fn pinned_totals() -> ReduceOptions {
    ReduceOptions {
        pin: vec!["mart_totals".into()],
        ..ReduceOptions::default()
    }
}

#[test]
fn a_pinned_output_is_not_unchanged_when_a_model_it_reads_changes_meaning() {
    let files = project();
    let mut edited = files.clone();
    edited.insert(
        "definitions/stg_orders.sqlx".into(),
        "config { type: \"view\" }\nSELECT id, amount, status FROM ${ref(\"orders\")} WHERE status = 'open'\n".into(),
    );
    let verification = verify_states(
        files,
        edited,
        &["mart_totals".to_string()],
        &pinned_totals(),
    )
    .unwrap();
    let kept = labels(&verification);
    assert_ne!(
        kept["p.d.mart_totals"], "unchanged",
        "{:?}",
        verification.outputs
    );
    assert_ne!(
        kept["p.d.mart_totals"], "proven",
        "{:?}",
        verification.outputs
    );
    assert_eq!(
        kept["p.d.mart_totals"], "unknown",
        "{:?}",
        verification.outputs
    );
    assert_eq!(verification.verdict(), "unknown");
    let reason = &verification
        .outputs
        .iter()
        .find(|o| o.model == "p.d.mart_totals")
        .unwrap()
        .reason;
    assert!(reason.contains("stg_orders"), "{reason}");
}

#[test]
fn a_pinned_output_holds_when_a_model_it_reads_changes_only_in_form() {
    let files = project();
    let mut edited = files.clone();
    edited.insert(
        "definitions/stg_orders.sqlx".into(),
        "config { type: \"view\" }\nSELECT id, amount, status FROM ${ref(\"orders\")} WHERE 'paid' = status\n".into(),
    );
    let verification = verify_states(
        files,
        edited,
        &["mart_totals".to_string()],
        &pinned_totals(),
    )
    .unwrap();
    let kept = labels(&verification);
    assert_ne!(
        kept["p.d.mart_totals"], "unchanged",
        "{:?}",
        verification.outputs
    );
    assert_ne!(
        kept["p.d.mart_totals"], "unknown",
        "{:?}",
        verification.outputs
    );
    assert_ne!(
        verification.verdict(),
        "unknown",
        "{:?}",
        verification.outputs
    );

    // and an untouched head is still unchanged
    let same = verify_states(
        project(),
        project(),
        &["mart_totals".to_string()],
        &pinned_totals(),
    )
    .unwrap();
    assert_eq!(labels(&same)["p.d.mart_totals"], "unchanged");
}

#[test]
fn a_plan_cannot_report_a_pinned_output_unchanged_after_an_upstream_edit() {
    // apply-plan proves the final state against the original with the same check as verify
    let plan = parse_plan(
        r#"{
          "keep": ["mart_totals"],
          "steps": [
            {"op": "edit", "files": {"definitions/stg_orders.sqlx":
               "config { type: \"view\" }\nSELECT id, amount, status FROM ${ref(\"orders\")} WHERE status = 'open'\n"}}
          ]
        }"#,
    )
    .unwrap();
    let options = ReduceOptions {
        pin: vec!["mart_totals".into()],
        ..options()
    };
    let run = apply_plan(project(), &plan, &[], &options).unwrap();
    let kept = labels(&run.verification);
    assert_eq!(
        kept["p.d.mart_totals"], "unknown",
        "{:?}",
        run.verification.outputs
    );
    assert!(!run.verification.verified());
}
