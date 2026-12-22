//! Axes, refusal and ranking of the moves of a rewrite search.
//!
//! The search lowers one number, the structural complexity. A fold lowers it and can still make
//! the project worse: the folded query now sits in each reader (a new group of duplicate SELECTs),
//! or the graph gets deeper or scans more. This module measures every state on separate **axes**
//! and does three things with them. None of them changes which moves are proved or what a proof
//! means.
//!
//! * **Axes** of a state: `complexity` (the structural score the search lowers), `duplication`
//!   and `depth` (the totals of those two axes of `untangle`, the same axis names `score_weights`
//!   uses), the counters `duplicate_groups` (groups of exact or near-duplicate SELECTs),
//!   `duplicate_sites` (the places those groups sit in) and `max_depth` (the longest chain of
//!   actions), and `scan_bytes` (estimated bytes read, only with cost data: see
//!   [`kumosql_analysis::cost`]).
//! * **Refusal.** With `score_weights` the search takes a candidate only when the weighted sum of
//!   the axis changes, `sum(weight * delta)` over `complexity`, `duplication` and `depth`, is
//!   below zero. With a worsening threshold it refuses a candidate that improves one of those
//!   axes while worsening another by more than the threshold (weighted units), unless worsening
//!   is allowed. A refused move is skipped like an excluded move: the search goes on from the
//!   state before it and the result is proved as always. Without both the search is unchanged.
//! * **Ranking.** Every move of the answer gets `benefit = -sum(weight * delta)` over those three
//!   axes (a weight not set counts 1), `risk = downstream readers + usage appearances +
//!   assumption categories`, and `score = benefit / (1 + risk)`. Moves are listed by score,
//!   largest first, ties by move id, so equal inputs rank equally. The inputs are shown.
//!
//! *Downstream readers*: actions that read, directly or through other actions, a table the move
//! changes or removes. *Usage appearances*: tables the move touches that a usage export names.
//! *Assumption categories*: distinct assumptions the move's proof rested on.

use kumosql_core::num::round_half_away;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use kumosql_analysis::cost::CostContext;
use kumosql_analysis::untangle::{score_pipeline, UntangleConfig};
use kumosql_pipeline::Pipeline;
use serde_json::{json, Map, Value};

use super::exclusions::move_id;

/// The axes the weights and the worsening rule apply to, in the names of `score_weights`.
pub const OBJECTIVE_AXES: [&str; 3] = ["complexity", "duplication", "depth"];

/// The documented score of a move.
pub const FORMULA: &str = "score = benefit / (1 + risk); benefit = -sum(weight * delta) over complexity, duplication and depth; risk = downstream readers + usage appearances + assumption categories";

/// How the search and the report treat the axes.
#[derive(Clone, Default)]
pub struct RankingConfig {
    /// `score_weights` of the config: a multiplier per axis (not set: 1). Not empty switches the
    /// weighted objective on.
    pub weights: BTreeMap<String, f64>,
    /// Refuse a move that improves one axis while worsening another by more than this
    /// (weighted units). `None`: no refusal.
    pub max_worsening: Option<f64>,
    /// Take moves the worsening rule would refuse (they are still flagged).
    pub allow_worsening: bool,
    /// Prices for the `scan_bytes` axis.
    pub cost: Option<Arc<CostContext>>,
    /// Tables the usage exports name.
    pub usage: Vec<String>,
}

impl RankingConfig {
    pub(super) fn refuses(&self) -> bool {
        !self.weights.is_empty() || (self.max_worsening.is_some() && !self.allow_worsening)
    }

    fn weight(&self, axis: &str) -> f64 {
        self.weights.get(axis).copied().unwrap_or(1.0)
    }
}

/// One state measured on every axis.
#[derive(Debug, Clone, PartialEq)]
pub struct Measure {
    pub complexity: f64,
    pub duplication: f64,
    pub depth: f64,
    pub duplicate_groups: usize,
    pub duplicate_sites: usize,
    pub max_depth: usize,
    pub scan_bytes: Option<u64>,
}

impl Measure {
    fn value(&self, axis: &str) -> Option<f64> {
        Some(match axis {
            "complexity" => self.complexity,
            "duplication" => self.duplication,
            "depth" => self.depth,
            "duplicate_groups" => self.duplicate_groups as f64,
            "duplicate_sites" => self.duplicate_sites as f64,
            "max_depth" => self.max_depth as f64,
            "scan_bytes" => self.scan_bytes? as f64,
            _ => return None,
        })
    }
}

const REPORTED: [&str; 7] = [
    "complexity",
    "duplication",
    "depth",
    "duplicate_groups",
    "duplicate_sites",
    "max_depth",
    "scan_bytes",
];

/// The axes that count things: whole numbers in the report.
const COUNTERS: [&str; 4] = [
    "duplicate_groups",
    "duplicate_sites",
    "max_depth",
    "scan_bytes",
];

/// Measures states, remembering what it measured.
pub(super) struct Measurer {
    cost: Option<Arc<CostContext>>,
    seen: RefCell<BTreeMap<Vec<(String, String)>, Measure>>,
}

impl Measurer {
    pub(super) fn new(config: &RankingConfig) -> Self {
        Measurer {
            cost: config.cost.clone(),
            seen: RefCell::new(BTreeMap::new()),
        }
    }

    /// `tables`: name to SELECT, as the user wrote them.
    pub(super) fn measure(&self, tables: &BTreeMap<String, String>, complexity: f64) -> Measure {
        let signature: Vec<(String, String)> =
            tables.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        if let Some(hit) = self.seen.borrow().get(&signature) {
            return hit.clone();
        }
        let pipeline = Pipeline::from_queries(signature.clone(), None);
        let report = score_pipeline(&pipeline, &UntangleConfig::default(), None);
        let axis = |name: &str| {
            report
                .axes
                .iter()
                .find(|a| a.axis == name)
                .map_or(0.0, |a| a.total)
        };
        let duplicates = report
            .findings
            .iter()
            .filter(|f| f.kind == "exact_duplicate" || f.kind == "near_duplicate");
        let (mut groups, mut sites) = (0usize, 0usize);
        for finding in duplicates {
            groups += 1;
            sites += if finding.sites.is_empty() {
                finding.models.len()
            } else {
                finding.sites.len()
            };
        }
        let scan_bytes = self.cost.as_ref().and_then(|cost| {
            let mut total = 0u64;
            for (name, sql) in tables {
                total = total.saturating_add(cost.estimate_query(name, sql).bytes.value()?);
            }
            Some(total)
        });
        let measure = Measure {
            complexity,
            duplication: round_half_away(axis("duplication"), 4),
            depth: round_half_away(axis("depth"), 4),
            duplicate_groups: groups,
            duplicate_sites: sites,
            max_depth: report.models.iter().map(|m| m.dag_depth).max().unwrap_or(0),
            scan_bytes,
        };
        self.seen.borrow_mut().insert(signature, measure.clone());
        measure
    }
}

/// Change in each axis from `before` to `after`, and the flags that follow from it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Evaluation {
    pub axes: Map<String, Value>,
    pub flags: Vec<&'static str>,
    /// `-sum(weight * delta)` over the objective axes.
    pub benefit: f64,
    /// Why the search must not take the move, when it must not.
    pub refusal: Option<String>,
}

pub(super) fn evaluate(config: &RankingConfig, before: &Measure, after: &Measure) -> Evaluation {
    let mut axes = Map::new();
    for name in REPORTED {
        if let (Some(b), Some(a)) = (before.value(name), after.value(name)) {
            let entry = if COUNTERS.contains(&name) {
                json!({"before": b as u64, "after": a as u64, "delta": (a - b) as i64})
            } else {
                json!({"before": round_half_away(b, 4), "after": round_half_away(a, 4), "delta": round_half_away(a - b, 4)})
            };
            axes.insert(name.to_string(), entry);
        }
    }
    let weighted = |axis: &str| {
        let delta = after.value(axis).unwrap_or(0.0) - before.value(axis).unwrap_or(0.0);
        (delta, round_half_away(delta * config.weight(axis), 4))
    };
    let total: f64 = OBJECTIVE_AXES.iter().map(|a| weighted(a).1).sum();
    let mut flags = Vec::new();
    if after.duplicate_groups > before.duplicate_groups {
        flags.push("creates_duplicate_group");
    }
    if after.duplicate_sites > before.duplicate_sites {
        flags.push("adds_duplicate_sites");
    }
    if after.max_depth > before.max_depth {
        flags.push("deepens_graph");
    }
    if matches!((before.scan_bytes, after.scan_bytes), (Some(b), Some(a)) if a > b) {
        flags.push("increases_scan_cost");
    }
    let mut refusal = None;
    if !config.weights.is_empty() && round_half_away(total, 4) >= 0.0 {
        refusal = Some(format!(
            "the weighted change of the axes is {} (not below 0)",
            round_half_away(total, 4)
        ));
    }
    if refusal.is_none() && !config.allow_worsening {
        if let Some(limit) = config.max_worsening {
            let improved = OBJECTIVE_AXES.iter().find(|a| weighted(a).0 < 0.0);
            let worst = OBJECTIVE_AXES
                .iter()
                .map(|a| (*a, weighted(a).1))
                .filter(|(_, w)| *w > limit)
                .max_by(|x, y| x.1.total_cmp(&y.1));
            if let (Some(better), Some((worse, by))) = (improved, worst) {
                refusal = Some(format!(
                    "it improves {better} but worsens {worse} by {by}, above the allowed {limit}"
                ));
            }
        }
    }
    Evaluation {
        axes,
        flags,
        benefit: round_half_away(-total, 4),
        refusal,
    }
}

/// A move the search left out because of the axes.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RefusedMove {
    pub text: String,
    pub reason: String,
    pub axes: Map<String, Value>,
    pub flags: Vec<String>,
}

/// One accepted move, with the states around it.
pub(super) struct Step {
    pub text: String,
    pub before: BTreeMap<String, String>,
    pub after: BTreeMap<String, String>,
    pub before_measure: Measure,
    pub after_measure: Measure,
    pub assumptions: Vec<String>,
}

/// The ranking of a result: the `move_ranking` block of the report.
#[derive(Debug, Clone, PartialEq)]
pub struct MoveRanking {
    pub json: Value,
}

fn readers_of(before: &BTreeMap<String, String>, touched: &BTreeSet<String>) -> usize {
    let pipeline = Pipeline::from_queries(before.iter().map(|(k, v)| (k.clone(), v.clone())), None);
    let downstream = pipeline.downstream();
    let by_lower: BTreeMap<String, &String> = pipeline
        .models
        .keys()
        .map(|k| (k.to_lowercase(), k))
        .collect();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut stack: Vec<String> = touched
        .iter()
        .filter_map(|t| by_lower.get(&t.to_lowercase()).map(|k| (*k).clone()))
        .collect();
    while let Some(key) = stack.pop() {
        for reader in downstream.get(&key).into_iter().flatten() {
            if seen.insert(reader.clone()) {
                stack.push(reader.clone());
            }
        }
    }
    seen.iter()
        .filter(|r| !touched.iter().any(|t| t.eq_ignore_ascii_case(r)))
        .count()
}

fn usage_hits(config: &RankingConfig, touched: &BTreeSet<String>) -> usize {
    let named = |t: &str, u: &str| {
        let (t, u) = (t.to_lowercase(), u.to_lowercase());
        t == u || t.ends_with(&format!(".{u}")) || u.ends_with(&format!(".{t}"))
    };
    touched
        .iter()
        .filter(|t| config.usage.iter().any(|u| named(t, u)))
        .count()
}

fn touched_by(step: &Step) -> BTreeSet<String> {
    let mut touched = BTreeSet::new();
    for (name, sql) in &step.before {
        if step.after.get(name) != Some(sql) {
            touched.insert(name.clone());
        }
    }
    for name in step.after.keys() {
        if !step.before.contains_key(name) {
            touched.insert(name.clone());
        }
    }
    touched
}

pub(super) fn build(
    config: &RankingConfig,
    steps: &[Step],
    refused: &[RefusedMove],
    start: &Measure,
    end: &Measure,
) -> MoveRanking {
    let mut moves: Vec<(f64, String, Value)> = Vec::new();
    for step in steps {
        let evaluation = evaluate(config, &step.before_measure, &step.after_measure);
        let touched = touched_by(step);
        let readers = readers_of(&step.before, &touched);
        let usage = usage_hits(config, &touched);
        let assumptions: BTreeSet<&String> = step.assumptions.iter().collect();
        let risk = readers + usage + assumptions.len();
        let score = round_half_away(evaluation.benefit / (1.0 + risk as f64), 4);
        let id = move_id(&step.text);
        moves.push((
            score,
            id.clone(),
            json!({
                "id": id, "move": step.text, "score": score,
                "score_inputs": {
                    "benefit": evaluation.benefit, "risk": risk,
                    "downstream_readers": readers, "usage_appearances": usage,
                    "assumption_categories": assumptions.len(),
                    "assumptions": assumptions,
                },
                "axes": evaluation.axes, "flags": evaluation.flags,
            }),
        ));
    }
    moves.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    let moves: Vec<Value> = moves
        .into_iter()
        .enumerate()
        .map(|(i, (_, _, mut m))| {
            m["rank"] = json!(i + 1);
            m
        })
        .collect();
    let total = evaluate(config, start, end);
    let weights: Map<String, Value> = OBJECTIVE_AXES
        .iter()
        .map(|a| (a.to_string(), json!(config.weight(a))))
        .collect();
    let refused: Vec<Value> = refused
        .iter()
        .map(|r| {
            json!({"id": move_id(&r.text), "move": r.text, "reason": r.reason,
                   "axes": r.axes, "flags": r.flags})
        })
        .collect();
    MoveRanking {
        json: json!({
            "formula": FORMULA,
            "weights": weights,
            "weighted_objective": !config.weights.is_empty(),
            "max_axis_worsening": config.max_worsening,
            "allow_worsening": config.allow_worsening,
            "moves": moves,
            "refused": refused,
            "totals": {"axes": total.axes, "flags": total.flags},
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tables(items: &[(&str, &str)]) -> BTreeMap<String, String> {
        items
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn measure_of(items: &[(&str, &str)]) -> Measure {
        let t = tables(items);
        Measurer::new(&RankingConfig::default()).measure(&t, 0.0)
    }

    fn shared_stage() -> (Measure, Measure) {
        let stage = "SELECT id, amount, region FROM shop.orders WHERE status = 'paid' AND amount > 0 AND region IS NOT NULL AND id IS NOT NULL";
        let before = measure_of(&[
            ("shop.stg", stage),
            (
                "shop.by_region",
                "SELECT region, SUM(amount) AS total FROM shop.stg GROUP BY region",
            ),
            (
                "shop.by_size",
                "SELECT region, COUNT(*) AS n FROM shop.stg GROUP BY region",
            ),
        ]);
        let after = measure_of(&[
            (
                "shop.by_region",
                "SELECT region, SUM(amount) AS total FROM shop.orders WHERE status = 'paid' AND amount > 0 AND region IS NOT NULL AND id IS NOT NULL GROUP BY region",
            ),
            (
                "shop.by_size",
                "SELECT region, COUNT(*) AS n FROM shop.orders WHERE status = 'paid' AND amount > 0 AND region IS NOT NULL AND id IS NOT NULL GROUP BY region",
            ),
        ]);
        (before, after)
    }

    #[test]
    fn a_fold_that_copies_logic_into_readers_is_flagged() {
        let (before, after) = shared_stage();
        let evaluation = evaluate(&RankingConfig::default(), &before, &after);
        assert!(
            after.duplicate_groups > before.duplicate_groups,
            "{before:?} {after:?}"
        );
        assert!(evaluation.flags.contains(&"creates_duplicate_group"));
        assert!(evaluation.refusal.is_none());
    }

    fn m(complexity: f64, duplication: f64, depth: f64, groups: usize) -> Measure {
        Measure {
            complexity,
            duplication,
            depth,
            duplicate_groups: groups,
            duplicate_sites: groups * 2,
            max_depth: 1,
            scan_bytes: None,
        }
    }

    #[test]
    fn a_move_that_improves_one_axis_and_worsens_another_is_refused_beyond_the_limit() {
        let before = m(10.0, 1.0, 0.0, 0);
        let after = m(8.0, 4.0, 0.0, 1);
        let mut config = RankingConfig {
            max_worsening: Some(2.0),
            ..RankingConfig::default()
        };
        let evaluation = evaluate(&config, &before, &after);
        let reason = evaluation.refusal.expect("refused");
        assert!(reason.contains("improves complexity") && reason.contains("worsens duplication"));
        assert!(evaluation.flags.contains(&"creates_duplicate_group"));
        // within the limit
        config.max_worsening = Some(3.0);
        assert!(evaluate(&config, &before, &after).refusal.is_none());
        // beyond the limit but allowed
        config.max_worsening = Some(2.0);
        config.allow_worsening = true;
        assert!(evaluate(&config, &before, &after).refusal.is_none());
        // a weight on the worsened axis moves it over the limit
        config.allow_worsening = false;
        config.max_worsening = Some(3.0);
        config.weights.insert("duplication".into(), 2.0);
        assert!(evaluate(&config, &before, &after).refusal.is_some());
        // a move that worsens an axis but improves none is not this rule's business
        let flat = evaluate(
            &RankingConfig {
                max_worsening: Some(0.0),
                ..Default::default()
            },
            &before,
            &m(10.0, 4.0, 0.0, 1),
        );
        assert!(flat.refusal.is_none());
    }

    #[test]
    fn weights_decide_whether_a_move_improves_the_objective() {
        let before = m(10.0, 1.0, 0.0, 0);
        let after = m(8.0, 4.0, 0.0, 1);
        let mut config = RankingConfig::default();
        config.weights.insert("complexity".into(), 1.0);
        config.weights.insert("duplication".into(), 1.0);
        let evaluation = evaluate(&config, &before, &after);
        assert_eq!(evaluation.benefit, -1.0);
        assert!(evaluation.refusal.expect("refused").contains("not below 0"));
        config.weights.insert("duplication".into(), 0.5);
        let evaluation = evaluate(&config, &before, &after);
        assert_eq!(evaluation.benefit, 0.5);
        assert!(evaluation.refusal.is_none());
    }

    fn step(text: &str, before: Measure, after: Measure, assumptions: &[&str]) -> Step {
        let one = tables(&[("shop.a", "SELECT 1 AS x")]);
        Step {
            text: text.into(),
            before: one.clone(),
            after: one,
            before_measure: before,
            after_measure: after,
            assumptions: assumptions.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn moves_are_ranked_by_benefit_against_risk_and_ties_go_to_the_id() {
        let config = RankingConfig::default();
        let steps = [
            step(
                "fold shop.b into shop.c",
                m(10.0, 0.0, 0.0, 0),
                m(6.0, 0.0, 0.0, 0),
                &["a", "b", "c"],
            ),
            step(
                "fold shop.d into shop.e",
                m(10.0, 0.0, 0.0, 0),
                m(8.0, 0.0, 0.0, 0),
                &[],
            ),
            step(
                "fold shop.f into shop.g",
                m(10.0, 0.0, 0.0, 0),
                m(8.0, 0.0, 0.0, 0),
                &[],
            ),
        ];
        let ranking = build(
            &config,
            &steps,
            &[],
            &m(10.0, 0.0, 0.0, 0),
            &m(4.0, 0.0, 0.0, 0),
        );
        let listed = ranking.json["moves"].as_array().unwrap();
        // 4 / (1 + 3) = 1 loses to 2 / (1 + 0) = 2; the equal two are ordered by id
        let scores: Vec<f64> = listed
            .iter()
            .map(|x| x["score"].as_f64().unwrap())
            .collect();
        assert_eq!(scores, [2.0, 2.0, 1.0]);
        let ids: Vec<&str> = listed.iter().map(|x| x["id"].as_str().unwrap()).collect();
        assert!(ids[0] < ids[1], "{ids:?}");
        assert_eq!(listed[2]["move"], "fold shop.b into shop.c");
        assert_eq!(listed[2]["rank"], 3);
        let inputs = &listed[2]["score_inputs"];
        assert_eq!(inputs["benefit"], 4.0);
        assert_eq!(inputs["risk"], 3);
        assert_eq!(inputs["assumption_categories"], 3);
        assert_eq!(ranking.json["totals"]["axes"]["complexity"]["delta"], -6.0);
    }

    #[test]
    fn downstream_readers_and_usage_raise_the_risk() {
        let before = tables(&[
            ("shop.a", "SELECT id FROM shop.src"),
            ("shop.b", "SELECT id FROM shop.a"),
            ("shop.c", "SELECT id FROM shop.b"),
        ]);
        let after = tables(&[
            ("shop.b", "SELECT id FROM shop.src"),
            ("shop.c", "SELECT id FROM shop.b"),
        ]);
        let step = Step {
            text: "fold shop.a into shop.b".into(),
            before,
            after,
            before_measure: m(6.0, 0.0, 0.0, 0),
            after_measure: m(4.0, 0.0, 0.0, 0),
            assumptions: Vec::new(),
        };
        let config = RankingConfig {
            usage: vec!["b".into()],
            ..RankingConfig::default()
        };
        let ranking = build(
            &config,
            &[step],
            &[],
            &m(6.0, 0.0, 0.0, 0),
            &m(4.0, 0.0, 0.0, 0),
        );
        let inputs = &ranking.json["moves"][0]["score_inputs"];
        // shop.a and shop.b change; shop.c reads them
        assert_eq!(inputs["downstream_readers"], 1);
        assert_eq!(inputs["usage_appearances"], 1);
        assert_eq!(inputs["risk"], 2);
    }
}
