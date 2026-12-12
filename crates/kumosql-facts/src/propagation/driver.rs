//! The propagator: rule registry, one-step application and the topological driver.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::graph::FactGraph;
use crate::ident::{FactId, Relation};
use crate::propagation::join::JoinRule;
use crate::propagation::rule::{DropReason, Dropped, InputFact, Outcome, PropagationRule};
use crate::propagation::single::{FilterRule, GroupRule, OpaqueRule, ProjectRule};
use crate::propagation::step::Step;
use crate::propagation::union::UnionRule;

/// A derivation the propagator recorded in the graph.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DerivationRecord {
    /// The concluded fact.
    pub fact: FactId,
    /// The rule name in the graph.
    pub rule: String,
    /// The exact premises.
    pub premises: Vec<FactId>,
}

/// A conclusion the graph refused (an ill-formed fact or circular support). Never silent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    /// The fact the rule tried to conclude, as text.
    pub description: String,
    /// The rule that concluded it.
    pub rule: String,
    /// Why the graph refused.
    pub error: String,
}

/// What happened at one step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepReport {
    /// The relation the step produced.
    pub output: Relation,
    /// The kind of step.
    pub step: String,
    /// The rule family that handled it.
    pub rule: String,
    /// Derivations recorded in the graph, in the order the rule produced them.
    pub derived: Vec<DerivationRecord>,
    /// Input facts that did not flow, each with its reason. Every input fact is either a
    /// premise of some derivation or listed here.
    pub dropped: Vec<Dropped>,
    /// Conclusions the graph refused.
    pub refused: Vec<Refusal>,
}

/// Why a step was not run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// The step is part of a dependency cycle (a model that reads itself, or two that read each
    /// other). No fact enters or leaves it.
    Cycle,
    /// Several steps produce the same relation, so the rows of that relation are not the output
    /// of any one of them.
    MultipleProducers,
}

/// A step that was not run, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedStep {
    /// The relation the step would have produced.
    pub output: Relation,
    /// The kind of step.
    pub step: String,
    /// Why it was skipped.
    pub reason: SkipReason,
    /// Details for diagnostics.
    pub detail: String,
}

/// Everything a propagation run did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PropagationReport {
    /// Versioned digest of the exact plan. Absent on legacy reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_fingerprint: Option<String>,
    /// The steps that ran, in the order they ran.
    pub steps: Vec<StepReport>,
    /// The steps that did not.
    pub skipped: Vec<SkippedStep>,
}

impl PropagationReport {
    /// Every dropped fact, in step order.
    pub fn dropped(&self) -> impl Iterator<Item = &Dropped> {
        self.steps.iter().flat_map(|s| s.dropped.iter())
    }

    /// Dropped facts at steps that produced `relation`.
    pub fn dropped_at<'a>(
        &'a self,
        relation: &'a Relation,
    ) -> impl Iterator<Item = &'a Dropped> + 'a {
        self.dropped().filter(move |d| &d.output == relation)
    }

    /// Every derivation recorded, in step order.
    pub fn derived(&self) -> impl Iterator<Item = &DerivationRecord> {
        self.steps.iter().flat_map(|s| s.derived.iter())
    }

    /// Every refused conclusion.
    pub fn refused(&self) -> impl Iterator<Item = &Refusal> {
        self.steps.iter().flat_map(|s| s.refused.iter())
    }
}

/// The steps of a pipeline, in any order. The driver orders them by the relations they read and
/// produce.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PropagationPlan {
    /// The steps.
    pub steps: Vec<Step>,
}

impl PropagationPlan {
    /// An empty plan.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a step.
    pub fn push(&mut self, step: impl Into<Step>) -> &mut Self {
        self.steps.push(step.into());
        self
    }

    /// Adds a step (builder style).
    #[must_use]
    pub fn with_step(mut self, step: impl Into<Step>) -> Self {
        self.steps.push(step.into());
        self
    }

    /// Adds every step of `steps`.
    pub fn extend(&mut self, steps: impl IntoIterator<Item = Step>) -> &mut Self {
        self.steps.extend(steps);
        self
    }

    /// The order steps run in, and the steps that cannot run.
    ///
    /// A step runs after every step that produces a relation it reads. A relation with several
    /// producers is produced by none of them. Steps on a dependency cycle are skipped; steps
    /// downstream of a cycle still run (with whatever is assumed on the cyclic relations).
    pub fn schedule(&self) -> (Vec<usize>, Vec<SkippedStep>) {
        let n = self.steps.len();
        let mut skipped: Vec<SkippedStep> = Vec::new();
        let mut live: Vec<bool> = vec![true; n];

        let mut producers: BTreeMap<&Relation, Vec<usize>> = BTreeMap::new();
        for (i, s) in self.steps.iter().enumerate() {
            producers.entry(s.output()).or_default().push(i);
        }
        for (relation, idx) in &producers {
            if idx.len() > 1 {
                for &i in idx {
                    live[i] = false;
                    skipped.push(SkippedStep {
                        output: (*relation).clone(),
                        step: self.steps[i].kind_name().to_owned(),
                        reason: SkipReason::MultipleProducers,
                        detail: format!("{} steps produce relation `{relation}`", idx.len()),
                    });
                }
            }
        }

        let mut order: Vec<usize> = Vec::new();
        let mut done: Vec<bool> = vec![false; n];
        loop {
            // Kahn over the live, not yet scheduled steps.
            let deps = |i: usize, live: &[bool], done: &[bool]| -> Vec<usize> {
                self.steps[i]
                    .inputs()
                    .into_iter()
                    .filter_map(|r| match producers.get(r) {
                        Some(p) if p.len() == 1 && live[p[0]] && !done[p[0]] => Some(p[0]),
                        _ => None,
                    })
                    .collect()
            };
            let mut progressed = true;
            while progressed {
                progressed = false;
                let ready: BTreeSet<(&Relation, usize)> = (0..n)
                    .filter(|&i| live[i] && !done[i] && deps(i, &live, &done).is_empty())
                    .map(|i| (self.steps[i].output(), i))
                    .collect();
                for (_, i) in ready {
                    done[i] = true;
                    order.push(i);
                    progressed = true;
                }
            }
            let leftover: Vec<usize> = (0..n).filter(|&i| live[i] && !done[i]).collect();
            if leftover.is_empty() {
                break;
            }
            // Leftovers are on a cycle or wait for one. Those that can reach themselves are the
            // cycle; remove them and schedule the rest.
            let mut cyclic = Vec::new();
            for &start in &leftover {
                let mut seen = BTreeSet::new();
                let mut stack = deps(start, &live, &done);
                let mut on_cycle = false;
                while let Some(x) = stack.pop() {
                    if x == start {
                        on_cycle = true;
                        break;
                    }
                    if seen.insert(x) {
                        stack.extend(deps(x, &live, &done));
                    }
                }
                if on_cycle {
                    cyclic.push(start);
                }
            }
            if cyclic.is_empty() {
                // Cannot happen, but never loop forever: skip everything left.
                cyclic = leftover;
            }
            for i in cyclic {
                live[i] = false;
                skipped.push(SkippedStep {
                    output: self.steps[i].output().clone(),
                    step: self.steps[i].kind_name().to_owned(),
                    reason: SkipReason::Cycle,
                    detail: format!(
                        "relation `{}` is part of a dependency cycle",
                        self.steps[i].output()
                    ),
                });
            }
        }
        skipped.sort_by(|a, b| (&a.output, &a.step).cmp(&(&b.output, &b.step)));
        (order, skipped)
    }
}

/// Which facts mention which relations, kept current while a plan runs.
struct RelationIndex {
    by_relation: BTreeMap<Relation, BTreeSet<FactId>>,
}

impl RelationIndex {
    fn from_graph(graph: &FactGraph) -> Self {
        let mut me = Self {
            by_relation: BTreeMap::new(),
        };
        for id in graph.ids() {
            if let Some(f) = graph.fact(id) {
                me.add(id, f);
            }
        }
        me
    }

    fn add(&mut self, id: &FactId, fact: &crate::fact::Fact) {
        for r in fact.relations() {
            self.by_relation
                .entry(r.clone())
                .or_default()
                .insert(id.clone());
        }
    }

    fn mentioning(&self, relations: &[&Relation]) -> BTreeSet<FactId> {
        relations
            .iter()
            .filter_map(|r| self.by_relation.get(*r))
            .flatten()
            .cloned()
            .collect()
    }
}

/// Carries facts across steps by rule, recording every conclusion as a derivation in the
/// [`FactGraph`].
///
/// ```
/// use kumosql_facts::*;
/// use kumosql_facts::propagation::*;
///
/// let mut graph = FactGraph::new();
/// graph.assume(Fact::unique("orders").columns(["id"]).build()?)?;
/// let plan = PropagationPlan::new()
///     .with_step(FilterStep::where_clause("orders", "recent", Predicate::gt(col("id"), lit(10))))
///     .with_step(ProjectStep::new("recent", "stg").column("order_id", "id"));
/// let report = Propagator::new().run(&plan, &mut graph);
/// assert!(report.dropped().next().is_none());
/// let stg_key = Fact::unique("stg").columns(["order_id"]).build()?;
/// assert!(graph.supported().contains(&stg_key.id()));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct Propagator {
    custom: Vec<Box<dyn PropagationRule>>,
    defaults: Vec<Box<dyn PropagationRule>>,
}

impl Default for Propagator {
    fn default() -> Self {
        Self::new()
    }
}

impl Propagator {
    /// The built-in rules: projection, filter, grouping, union, the join placeholder and the
    /// opaque fallback.
    pub fn new() -> Self {
        Self {
            custom: Vec::new(),
            defaults: vec![
                Box::new(ProjectRule),
                Box::new(FilterRule),
                Box::new(GroupRule),
                Box::new(UnionRule),
                Box::new(JoinRule),
                Box::new(OpaqueRule),
            ],
        }
    }

    /// Registers a rule that is consulted **before** the built-ins and every rule registered
    /// earlier. The first rule whose [`handles`](PropagationRule::handles) accepts a step runs.
    #[must_use]
    pub fn with_rule(mut self, rule: impl PropagationRule + 'static) -> Self {
        self.custom.insert(0, Box::new(rule));
        self
    }

    /// Replaces every built-in rule with `rule`'s own handling: only registered rules run, and
    /// a step none of them handles is treated as opaque.
    #[must_use]
    pub fn without_default_rules(mut self) -> Self {
        self.defaults = vec![Box::new(OpaqueRule)];
        self
    }

    fn rule_for(&self, step: &Step) -> &dyn PropagationRule {
        self.custom
            .iter()
            .chain(self.defaults.iter())
            .find(|r| r.handles(step))
            .map(|r| r.as_ref())
            .unwrap_or(&OpaqueRule)
    }

    /// Applies one step to the graph. Every fact of the graph that mentions a relation the step
    /// reads is offered to the rule.
    pub fn apply_step(&self, graph: &mut FactGraph, step: &Step) -> StepReport {
        let mut index = RelationIndex::from_graph(graph);
        self.apply_indexed(graph, step, &mut index)
    }

    /// Runs every step of `plan` in dependency order. Never fails: what cannot be carried is
    /// reported as dropped, skipped or refused.
    pub fn run(&self, plan: &PropagationPlan, graph: &mut FactGraph) -> PropagationReport {
        let (order, skipped) = plan.schedule();
        let mut index = RelationIndex::from_graph(graph);
        let mut report = PropagationReport {
            plan_fingerprint: plan.fingerprint(),
            steps: Vec::with_capacity(order.len()),
            skipped,
        };
        for i in order {
            report
                .steps
                .push(self.apply_indexed(graph, &plan.steps[i], &mut index));
        }
        report
    }

    fn apply_indexed(
        &self,
        graph: &mut FactGraph,
        step: &Step,
        index: &mut RelationIndex,
    ) -> StepReport {
        let rule = self.rule_for(step);
        let relations = step.inputs();
        let inputs: Vec<InputFact> = index
            .mentioning(&relations)
            .into_iter()
            .filter_map(|id| {
                graph.fact(&id).map(|fact| InputFact {
                    id: id.clone(),
                    fact: fact.clone(),
                })
            })
            .collect();

        let mut outcome = Outcome::new();
        rule.propagate(step, &inputs, &mut outcome);
        let (derived, reported) = outcome.into_parts();

        let mut report = StepReport {
            output: step.output().clone(),
            step: step.kind_name().to_owned(),
            rule: rule.name().to_owned(),
            derived: Vec::new(),
            dropped: Vec::new(),
            refused: Vec::new(),
        };
        let mut consumed: BTreeSet<FactId> = BTreeSet::new();
        for d in derived {
            match graph.derive(d.fact.clone(), d.rule.clone(), d.premises.clone()) {
                Ok(id) => {
                    if let Some(f) = graph.fact(&id) {
                        index.add(&id, f);
                    }
                    consumed.extend(d.premises.iter().cloned());
                    let record = DerivationRecord {
                        fact: id,
                        rule: d.rule,
                        premises: d.premises,
                    };
                    if !report.derived.contains(&record) {
                        report.derived.push(record);
                    }
                }
                Err(e) => report.refused.push(Refusal {
                    description: d.fact.to_string(),
                    rule: d.rule,
                    error: e.to_string(),
                }),
            }
        }

        let mut listed: BTreeSet<FactId> = BTreeSet::new();
        for d in reported {
            if consumed.contains(&d.fact) || !listed.insert(d.fact.clone()) {
                continue;
            }
            report.dropped.push(Dropped {
                fact: d.fact,
                output: step.output().clone(),
                step: step.kind_name().to_owned(),
                reason: d.reason,
                detail: d.detail,
            });
        }
        for f in &inputs {
            if !consumed.contains(&f.id) && !listed.contains(&f.id) {
                report.dropped.push(Dropped {
                    fact: f.id.clone(),
                    output: step.output().clone(),
                    step: step.kind_name().to_owned(),
                    reason: DropReason::NotCarried,
                    detail: "no rule carried this fact across the step".to_owned(),
                });
            }
        }
        report.dropped.sort_by(|a, b| a.fact.cmp(&b.fact));
        report
    }
}
