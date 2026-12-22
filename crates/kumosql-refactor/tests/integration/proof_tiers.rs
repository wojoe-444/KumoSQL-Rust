//! Proof routes, tiers and unlockers of `consolidate` and `shared-models`. All names are invented.

use std::collections::BTreeMap;

use kumosql_pipeline::{load_from_files, Model, ModelKind, Pipeline, SourceSchema, Target};
use kumosql_prover::admission::AdmissionPolicy;
use kumosql_refactor::consolidate::{consolidate_tables, ConsolidateOptions};
use kumosql_refactor::proof_tiers::{
    rank_key, MissingInput, ProvedBy, Tier, Unlocker, FLAG_ERROR_SCOPE,
};
use kumosql_refactor::shared_models::{
    candidate_tiers, extract_shared_model, order_candidates, repeated_ctes, CandidateTier,
    ExtractOptions,
};
use serde_json::{json, Value};

fn schema() -> SourceSchema {
    let mut schema = SourceSchema::new();
    let mut columns = indexmap::IndexMap::new();
    for (c, t) in [("id", "INT64"), ("amount", "INT64"), ("status", "STRING")] {
        columns.insert(c.to_string(), t.to_string());
    }
    schema.insert("p.raw.orders".into(), columns);
    schema
}

fn pipeline(models: Vec<(&str, ModelKind, &str)>) -> Pipeline {
    Pipeline::new(
        models
            .into_iter()
            .map(|(name, kind, sql)| Model::new(Target::new("p", "d", name), kind, sql)),
        vec![Target::new("p", "raw", "orders")],
        schema(),
    )
}

fn accepting() -> ConsolidateOptions {
    ConsolidateOptions {
        admission: AdmissionPolicy {
            authorized_facts: false,
            accept_error_scope: true,
            authorized_column_types: false,
        },
        ..ConsolidateOptions::default()
    }
}

/// A view and a consumer that reads it, neither able to fail at run time.
fn plain_fold() -> Pipeline {
    pipeline(vec![
        (
            "a",
            ModelKind::View,
            "SELECT o.id, o.amount FROM `p.raw.orders` AS o WHERE o.status = 'paid'",
        ),
        (
            "c",
            ModelKind::Table,
            "SELECT id FROM `p.d.a` WHERE id > 10",
        ),
    ])
}

/// The same fold, but the view does arithmetic that can overflow.
fn arithmetic_fold() -> Pipeline {
    pipeline(vec![
        (
            "a",
            ModelKind::View,
            "SELECT id, amount * 2 AS amount FROM `p.raw.orders` WHERE status = 'paid'",
        ),
        (
            "c",
            ModelKind::Table,
            "SELECT id, amount FROM `p.d.a` WHERE amount > 10",
        ),
    ])
}

fn tables() -> [String; 1] {
    ["a".to_string()]
}

#[test]
fn a_fold_that_is_the_same_query_after_renaming_aliases_is_proved_by_congruence() {
    let p = plain_fold();
    let result = consolidate_tables(&p, &tables(), "c", &ConsolidateOptions::default()).unwrap();
    assert!(result.proven(), "{}", result.to_json());
    assert_eq!(result.tier, Tier::Proved);
    assert_eq!(result.proved_by, Some(ProvedBy::Congruence));
    let out = result.to_json();
    assert_eq!(out["tier"], json!("proved"));
    assert_eq!(out["proved_by"], json!("congruence"));
    assert!(out.get("unknown_reason").is_none() && out.get("unlockers").is_none());
}

#[test]
fn a_fold_that_can_fail_at_run_time_is_left_to_the_prover() {
    let p = arithmetic_fold();
    let result = consolidate_tables(&p, &tables(), "c", &accepting()).unwrap();
    assert!(result.proven(), "{}", result.to_json());
    assert_eq!(result.tier, Tier::Proved);
    assert_eq!(result.proved_by, Some(ProvedBy::Prover));
    assert_eq!(result.to_json()["proved_by"], json!("prover"));
}

#[test]
fn a_proof_the_policy_refuses_is_conditional_with_a_flag_unlocker_and_no_unknown_reason() {
    let p = arithmetic_fold();
    let result = consolidate_tables(&p, &tables(), "c", &ConsolidateOptions::default()).unwrap();
    assert_eq!(result.status, "unknown", "{}", result.to_json());
    assert_eq!(result.tier, Tier::Conditional);
    assert!(result.unknown_reason.is_none(), "a proof exists");
    assert!(
        result.unlockers.contains(&Unlocker::flag(FLAG_ERROR_SCOPE)),
        "{:?}",
        result.unlockers
    );
    let out = result.to_json();
    assert_eq!(out["tier"], json!("conditional"));
    assert!(out.get("unknown_reason").is_none());
    assert_eq!(out["unlockers"][0]["kind"], json!("flag"));
    assert_eq!(out["unlockers"][0]["flag"], json!(FLAG_ERROR_SCOPE));
    // a refused fold is previewed but the pipeline is untouched
    assert!(result.sql.starts_with("WITH a AS"), "{}", result.sql);
    assert_eq!(
        p.models["p.d.c"].sql,
        "SELECT id, amount FROM `p.d.a` WHERE amount > 10"
    );
}

#[test]
fn a_timed_out_proof_is_unknown_with_the_timeout_reason() {
    let p = arithmetic_fold();
    let options = ConsolidateOptions {
        timeout: Some(std::time::Duration::ZERO),
        ..accepting()
    };
    let result = consolidate_tables(&p, &tables(), "c", &options).unwrap();
    assert_eq!(result.status, "unknown", "{}", result.to_json());
    assert!(result.timed_out);
    let out = result.to_json();
    assert_eq!(out["unknown_reason"]["code"], json!("timeout"));
    assert_eq!(
        out["unknown_reason"]["resolution"]["kind"],
        json!("raise_limit")
    );
    assert_ne!(out["tier"], json!("proved"));
}

#[test]
fn an_unstable_selection_is_unknown_as_nondeterministic() {
    let p = pipeline(vec![
        (
            "a",
            ModelKind::View,
            "SELECT id, amount FROM `p.raw.orders` ORDER BY amount LIMIT 5",
        ),
        ("c", ModelKind::Table, "SELECT id FROM `p.d.a` WHERE id > 1"),
    ]);
    let result = consolidate_tables(&p, &tables(), "c", &ConsolidateOptions::default()).unwrap();
    assert_eq!(result.status, "unknown", "{}", result.to_json());
    assert_ne!(result.tier, Tier::Proved);
    let out = result.to_json();
    assert_eq!(out["unknown_reason"]["code"], json!("nondeterministic"));
    assert_eq!(
        out["unknown_reason"]["resolution"]["kind"],
        json!("revise_input")
    );
}

// ---- shared models ----

const SETTINGS: &str = "defaultProject: p\ndefaultDataset: d\n";
const ORDERS: &str =
    "config { type: \"declaration\", database: \"p\", schema: \"raw\", name: \"orders\" }\n";

fn project(a_body: &str, b_body: &str) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    files.insert("workflow_settings.yaml".to_string(), SETTINGS.to_string());
    files.insert("definitions/orders.sqlx".to_string(), ORDERS.to_string());
    files.insert(
        "definitions/a.sqlx".to_string(),
        format!("config {{ type: \"table\" }}\nWITH paid AS (\n  {a_body}\n)\nSELECT id, amount FROM paid\n"),
    );
    files.insert(
        "definitions/b.sqlx".to_string(),
        format!("config {{ type: \"view\" }}\nWITH paid AS (\n  {b_body}\n)\nSELECT id FROM paid WHERE amount > 10\n"),
    );
    files
}

const SAME: &str =
    "SELECT id, amount, status FROM ${ref(\"orders\")} WHERE status = 'paid' AND amount > 0";

fn tier_of_only_group(files: &BTreeMap<String, String>) -> CandidateTier {
    let pipeline = load_from_files(files, None).unwrap();
    let groups = repeated_ctes(&pipeline, files, 3);
    assert!(!groups.is_empty());
    let options = ExtractOptions {
        pipeline: Some(&pipeline),
        min_nodes: Some(3),
        ..ExtractOptions::default()
    };
    let report = candidate_tiers(files, &groups, &options);
    report.candidates.into_iter().next().unwrap()
}

#[test]
fn identical_bodies_are_proved_by_construction() {
    let files = project(SAME, SAME);
    let pipeline = load_from_files(&files, None).unwrap();
    let groups = repeated_ctes(&pipeline, &files, 3);
    let group = groups.iter().find(|g| g.sites.len() == 2).unwrap();
    let options = ExtractOptions {
        pipeline: Some(&pipeline),
        min_nodes: Some(3),
        ..ExtractOptions::default()
    };
    let patch = extract_shared_model(&files, &group.id, &options).unwrap();
    let edited: Vec<_> = patch.checks.iter().filter(|c| c.role == "edited").collect();
    assert_eq!(edited.len(), 2, "{:?}", patch.checks);
    for check in &edited {
        assert_eq!(check.proved_by, Some(ProvedBy::ByConstruction), "{check:?}");
        assert!(check.unknown_reason.is_none());
    }
    assert_eq!(patch.tier().tier, Tier::Proved);
    assert_eq!(patch.tier().proved_by, Some(ProvedBy::ByConstruction));
    let out = patch.to_json();
    assert_eq!(out["tier"], json!("proved"));
    assert_eq!(out["proved_by"], json!("by_construction"));
}

#[test]
fn bodies_that_differ_only_by_alias_are_proved_by_congruence() {
    let files = project(
        "SELECT o.id, o.amount, o.status FROM ${ref(\"orders\")} AS o WHERE o.status = 'paid' AND o.amount > 0",
        "SELECT x.id, x.amount, x.status FROM ${ref(\"orders\")} AS x WHERE x.status = 'paid' AND x.amount > 0",
    );
    let pipeline = load_from_files(&files, None).unwrap();
    let groups = repeated_ctes(&pipeline, &files, 3);
    let group = groups
        .iter()
        .find(|g| g.sites.len() == 2)
        .expect("alias-renamed bodies are one group");
    let options = ExtractOptions {
        pipeline: Some(&pipeline),
        min_nodes: Some(3),
        ..ExtractOptions::default()
    };
    let patch = extract_shared_model(&files, &group.id, &options).unwrap();
    let tier = patch.tier();
    assert_eq!(tier.tier, Tier::Proved, "{}", patch.to_json());
    assert!(
        matches!(
            tier.proved_by,
            Some(ProvedBy::Congruence) | Some(ProvedBy::ByConstruction)
        ),
        "{}",
        patch.to_json()
    );
}

#[test]
fn a_caller_supplied_prover_never_takes_a_fast_route() {
    let files = project(SAME, SAME);
    let pipeline = load_from_files(&files, None).unwrap();
    let groups = repeated_ctes(&pipeline, &files, 3);
    let group = groups.iter().find(|g| g.sites.len() == 2).unwrap();
    let prove = |_: &str, _: &str| kumosql_prover::EquivalenceResult::unknown("declined");
    let options = ExtractOptions {
        pipeline: Some(&pipeline),
        min_nodes: Some(3),
        prove: Some(&prove),
        ..ExtractOptions::default()
    };
    let patch = extract_shared_model(&files, &group.id, &options).unwrap();
    assert_ne!(patch.tier().tier, Tier::Proved, "{}", patch.to_json());
    assert!(patch
        .checks
        .iter()
        .all(|c| c.proved_by != Some(ProvedBy::ByConstruction)));
}

#[test]
fn a_group_with_a_dataform_expression_needs_the_compiled_graph() {
    let files = project(
        "SELECT id, amount, status FROM ${ref(\"orders\")} WHERE amount > ${constants.floor}",
        "SELECT id, amount, status FROM ${ref(\"orders\")} WHERE amount > ${constants.floor}",
    );
    let pipeline = load_from_files(&files, None).unwrap();
    let groups = repeated_ctes(&pipeline, &files, 3);
    let options = ExtractOptions {
        pipeline: Some(&pipeline),
        min_nodes: Some(3),
        ..ExtractOptions::default()
    };
    let report = candidate_tiers(&files, &groups, &options);
    let masked = report
        .candidates
        .iter()
        .find(|c| {
            c.unknown_reason
                .as_ref()
                .is_some_and(|r| r.code.as_str() == "masked_template")
        })
        .unwrap_or_else(|| panic!("{:?}", report.candidates));
    assert_eq!(masked.tier, Tier::Conditional);
    assert_eq!(
        masked.unlockers,
        vec![Unlocker::missing(MissingInput::Compiled)]
    );
    assert_eq!(masked.rank, Some(1));
}

#[test]
fn a_proved_candidate_has_no_rank_and_no_unlockers() {
    let candidate = tier_of_only_group(&project(SAME, SAME));
    assert_eq!(candidate.tier, Tier::Proved);
    assert!(candidate.unlockers.is_empty() && candidate.rank.is_none());
    let out = candidate.to_json();
    assert_eq!(out["tier"], json!("proved"));
    assert!(out.get("rank").is_none());
}

// ---- ranking ----

fn candidate(group: &str, tier: Tier, unlockers: Vec<Unlocker>) -> CandidateTier {
    CandidateTier {
        group: group.to_string(),
        tier,
        proved_by: None,
        unknown_reason: None,
        unlockers,
        rank: None,
    }
}

#[test]
fn conditional_candidates_rank_by_fewest_then_cheapest_unlockers_then_id() {
    let flag = Unlocker::flag("--stable-selection");
    let schema = Unlocker::missing(MissingInput::Schema);
    let facts = Unlocker::missing(MissingInput::Facts);
    let assumption = Unlocker::assumption("amount is never negative", "SELECT COUNT(*) FROM t");
    let ordered = order_candidates(vec![
        candidate("g-refuted", Tier::Refuted, vec![]),
        candidate("g-unknown", Tier::Unknown, vec![]),
        candidate(
            "g-three",
            Tier::Conditional,
            vec![flag.clone(), schema.clone(), facts.clone()],
        ),
        candidate("g-b", Tier::Conditional, vec![schema.clone()]),
        candidate("g-a", Tier::Conditional, vec![schema.clone()]),
        candidate("g-assumption", Tier::Conditional, vec![assumption.clone()]),
        candidate("g-flag", Tier::Conditional, vec![flag.clone()]),
        candidate("g-two", Tier::Conditional, vec![flag.clone(), assumption]),
        candidate("g-proved", Tier::Proved, vec![]),
    ]);
    let ids: Vec<&str> = ordered.iter().map(|c| c.group.as_str()).collect();
    assert_eq!(
        ids,
        [
            "g-proved",
            "g-flag", // one unlocker, cost 1
            "g-a",    // one unlocker, cost 2, id breaks the tie
            "g-b",
            "g-assumption", // one unlocker, cost 4
            "g-two",        // two unlockers
            "g-three",      // three unlockers
            "g-unknown",
            "g-refuted",
        ]
    );
    let ranks: Vec<Option<usize>> = ordered.iter().map(|c| c.rank).collect();
    assert_eq!(
        ranks,
        [
            None,
            Some(1),
            Some(2),
            Some(3),
            Some(4),
            Some(5),
            Some(6),
            None,
            None
        ]
    );
    // the same input in any order gives the same ranking
    let again = order_candidates(ordered.iter().rev().cloned().collect());
    assert_eq!(again, ordered);
}

#[test]
fn the_rank_key_is_count_then_cost_then_id() {
    let flag = Unlocker::flag("--stable-selection");
    let schema = Unlocker::missing(MissingInput::Schema);
    let one_flag = std::slice::from_ref(&flag);
    let one_schema = std::slice::from_ref(&schema);
    let two_flags = [flag.clone(), flag.clone()];
    assert!(rank_key(one_flag, "z") < rank_key(one_schema, "a"));
    assert!(rank_key(one_schema, "z") < rank_key(&two_flags, "a"));
    assert!(rank_key(one_flag, "a") < rank_key(one_flag, "b"));
}

#[test]
fn unlockers_serialize_with_a_kind_tag() {
    let value: Value = serde_json::to_value([
        Unlocker::assumption("x holds", "SELECT 0"),
        Unlocker::flag("--stable-selection"),
        Unlocker::missing(MissingInput::Contracts),
    ])
    .unwrap();
    assert_eq!(
        value,
        json!([
            {"kind": "assumption", "assumption": "x holds", "check_sql": "SELECT 0"},
            {"kind": "flag", "flag": "--stable-selection"},
            {"kind": "missing_input", "input": "contracts"},
        ])
    );
}

#[test]
fn a_consumer_that_reads_the_clock_is_left_to_the_prover() {
    let mut files = project(SAME, SAME);
    files.insert(
        "definitions/b.sqlx".to_string(),
        format!("config {{ type: \"view\" }}\nWITH paid AS (\n  {SAME}\n)\nSELECT id, CURRENT_DATE() AS day FROM paid WHERE amount > 10\n"),
    );
    let pipeline = load_from_files(&files, None).unwrap();
    let groups = repeated_ctes(&pipeline, &files, 3);
    let group = groups.iter().find(|g| g.sites.len() == 2).unwrap();
    let options = ExtractOptions {
        pipeline: Some(&pipeline),
        min_nodes: Some(3),
        ..ExtractOptions::default()
    };
    let patch = extract_shared_model(&files, &group.id, &options).unwrap();
    let b = patch
        .checks
        .iter()
        .find(|c| c.role == "edited" && c.model.ends_with(".b"))
        .unwrap();
    assert_ne!(b.proved_by, Some(ProvedBy::ByConstruction), "{b:?}");
}
