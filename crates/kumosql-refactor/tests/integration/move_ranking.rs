//! Axes, flags, ranking and refusal of the moves of a reduction. Synthetic projects with
//! invented names, offline.

use std::sync::Arc;

use kumosql_analysis::cost::{CostContext, CostRates, CostStats, DryRuns};
use kumosql_refactor::project_reduction::{reduce_files, ReduceOptions};
use kumosql_refactor::table_minimizer::RankingConfig;
use serde_json::Value;

fn keep() -> Vec<String> {
    vec!["mart_totals".to_string(), "mart_large".to_string()]
}

fn options() -> ReduceOptions {
    ReduceOptions {
        max_seconds: 600.0,
        ..ReduceOptions::default()
    }
}

fn run(ranking: RankingConfig) -> kumosql_refactor::project_reduction::ProjectReduction {
    let options = ReduceOptions {
        ranking,
        ..options()
    };
    reduce_files(crate::stacking::project(), &keep(), &options).unwrap()
}

fn ranking_of(reduction: &kumosql_refactor::project_reduction::ProjectReduction) -> Value {
    reduction.to_json()["move_ranking"].clone()
}

#[test]
fn every_move_reports_its_axes_score_inputs_and_the_project_totals() {
    let reduction = run(RankingConfig::default());
    assert!(reduction.verified, "{:?}", reduction.notes);
    let ranking = ranking_of(&reduction);
    let moves = ranking["moves"].as_array().unwrap();
    assert_eq!(moves.len(), reduction.moves.len());
    assert!(!moves.is_empty());
    let first = &moves[0];
    assert_eq!(first["rank"], 1);
    assert_eq!(first["id"], reduction.move_ids[0]["id"]);
    for axis in [
        "complexity",
        "duplication",
        "depth",
        "duplicate_groups",
        "duplicate_sites",
        "max_depth",
    ] {
        let entry = &first["axes"][axis];
        assert!(
            entry["before"].is_number() && entry["after"].is_number(),
            "{axis}"
        );
    }
    // the fold lowers the structural score and the graph depth
    assert!(first["axes"]["complexity"]["delta"].as_f64().unwrap() < 0.0);
    assert!(first["axes"]["max_depth"]["delta"].as_i64().unwrap() < 0);
    // the inputs of the score are shown and add up
    let inputs = &first["score_inputs"];
    let risk = inputs["downstream_readers"].as_u64().unwrap()
        + inputs["usage_appearances"].as_u64().unwrap()
        + inputs["assumption_categories"].as_u64().unwrap();
    assert_eq!(inputs["risk"].as_u64().unwrap(), risk);
    let expected = (inputs["benefit"].as_f64().unwrap() / (1.0 + risk as f64) * 1e4).round() / 1e4;
    assert_eq!(first["score"].as_f64().unwrap(), expected);
    assert!(ranking["formula"]
        .as_str()
        .unwrap()
        .contains("benefit / (1 + risk)"));
    // one move: the project total is that move
    assert_eq!(
        ranking["totals"]["axes"]["complexity"]["delta"],
        first["axes"]["complexity"]["delta"]
    );
    assert_eq!(ranking["refused"].as_array().unwrap().len(), 0);
}

#[test]
fn the_ranking_is_deterministic() {
    let first = ranking_of(&run(RankingConfig::default()));
    let second = ranking_of(&run(RankingConfig::default()));
    assert_eq!(first, second);
}

#[test]
fn weights_that_still_improve_leave_the_moves_unchanged() {
    let plain = run(RankingConfig::default());
    let weighted = run(RankingConfig {
        weights: [
            ("complexity".to_string(), 2.0),
            ("duplication".to_string(), 1.0),
        ]
        .into(),
        ..RankingConfig::default()
    });
    assert_eq!(plain.moves, weighted.moves);
    assert_eq!(plain.patch(), weighted.patch());
    assert_eq!(ranking_of(&weighted)["weighted_objective"], true);
}

#[test]
fn a_refused_move_is_reported_and_the_patch_is_still_verified() {
    // every axis weighs nothing, so no move improves the objective
    let reduction = run(RankingConfig {
        weights: [
            ("complexity".to_string(), 0.0),
            ("duplication".to_string(), 0.0),
            ("depth".to_string(), 0.0),
        ]
        .into(),
        ..RankingConfig::default()
    });
    assert!(reduction.verified, "{:?}", reduction.notes);
    assert!(reduction.moves.is_empty(), "{:?}", reduction.moves);
    assert!(!reduction
        .files
        .iter()
        .any(|f| f.path.ends_with("stg_orders.sqlx")));
    let refused = &ranking_of(&reduction)["refused"];
    assert_eq!(
        refused[0]["move"],
        "fold p.d.stg_orders into p.d.mart_large, p.d.mart_totals"
    );
    assert!(refused[0]["reason"]
        .as_str()
        .unwrap()
        .contains("not below 0"));
    assert!(refused[0]["id"].as_str().unwrap().starts_with("m-"));
    assert!(refused[0]["axes"]["complexity"]["delta"].as_f64().unwrap() < 0.0);
}

#[test]
fn a_zero_limit_takes_a_move_that_worsens_nothing() {
    // the fold improves complexity and depth and worsens nothing: a zero limit takes it
    let reduction = run(RankingConfig {
        max_worsening: Some(0.0),
        ..RankingConfig::default()
    });
    assert_eq!(reduction.moves.len(), 1);
    assert!(ranking_of(&reduction)["refused"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(ranking_of(&reduction)["max_axis_worsening"], 0.0);
}

fn stats() -> Arc<CostContext> {
    // the intermediate view is small; the source is large: reading the source twice costs more
    let lines = "{\"table_schema\":\"raw\",\"table_name\":\"orders\",\"total_rows\":10,\"total_logical_bytes\":1000}\n{\"table_schema\":\"d\",\"table_name\":\"stg_orders\",\"total_rows\":4,\"total_logical_bytes\":300}\n";
    let stats = CostStats::parse(lines, "stats.jsonl").unwrap();
    Arc::new(CostContext::new(
        stats,
        DryRuns::default(),
        CostRates::default(),
    ))
}

#[test]
fn scan_cost_is_an_axis_when_statistics_are_given() {
    let without = ranking_of(&run(RankingConfig::default()));
    assert!(without["moves"][0]["axes"].get("scan_bytes").is_none());
    let reduction = run(RankingConfig {
        cost: Some(stats()),
        ..RankingConfig::default()
    });
    let ranking = ranking_of(&reduction);
    let scan = &ranking["moves"][0]["axes"]["scan_bytes"];
    // before: the view reads the source once and two marts read the view; after: two reads of the source
    assert_eq!(scan["before"], 1000 + 300 + 300);
    assert_eq!(scan["after"], 2000);
    assert!(ranking["moves"][0]["flags"]
        .as_array()
        .unwrap()
        .contains(&Value::from("increases_scan_cost")));
    assert_eq!(ranking["totals"]["axes"]["scan_bytes"]["delta"], 400);
}
