//! The derivation graph: facts, alternative derivations and deterministic explanations.
//!
//! A [`FactGraph`] is a set of facts keyed by [`FactId`]. A fact is **given** (an assumption
//! the caller chooses to rely on) and/or has any number of **derivations**, each naming a rule
//! and the exact premise ids it consumed. A fact is **supported** when it is given, or some
//! derivation has only supported premises.
//!
//! The graph is acyclic by construction: a derivation that would make a fact (transitively)
//! depend on itself is rejected, even when the fact is also given elsewhere. Circular
//! justification therefore never looks like support.
//!
//! The graph records logic only. Origin, enforcement, verification and freshness of a given
//! fact are the business of the layers above (see issue #57) and attach by [`FactId`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::fact::{Fact, FactError};
use crate::ident::{DerivationId, FactId};

/// Schema identifier of the serialized graph.
pub const GRAPH_SCHEMA: &str = "kumosql/facts/v1";

/// One way a fact follows from other facts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Derivation {
    /// Identity of this derivation (conclusion, rule and premises).
    pub id: DerivationId,
    /// The inference rule, as named by the layer that applied it (for example
    /// `lineage/rename`). Free text; it is part of the derivation identity.
    pub rule: String,
    /// The exact premise facts, sorted and unique. May be empty for a rule that needs none.
    pub premises: Vec<FactId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Node {
    fact: Fact,
    given: bool,
    derivations: Vec<Derivation>,
}

/// Why a graph operation was refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum GraphError {
    /// The fact is ill-formed.
    #[error("invalid fact: {0}")]
    InvalidFact(#[from] FactError),
    /// A premise is not in the graph.
    #[error("unknown premise {0}")]
    UnknownPremise(FactId),
    /// A fact is not in the graph.
    #[error("unknown fact {0}")]
    UnknownFact(FactId),
    /// The derivation (or loaded graph) makes a fact depend on itself. For a rejected
    /// derivation the first and last ids are the conclusion.
    #[error("circular support: {}", display_ids(.cycle))]
    CircularSupport {
        /// The dependency cycle, or for a loaded graph the facts that could not be ordered.
        cycle: Vec<FactId>,
    },
    /// The rule name is empty or has control characters.
    #[error("rule name is empty or contains control characters")]
    BadRule,
    /// A fact id to disable is not an assumption of the graph.
    #[error("fact {0} is not an assumption")]
    NotAssumed(FactId),
    /// A serialized graph is inconsistent (unknown schema, id mismatch, duplicate node).
    #[error("malformed graph: {0}")]
    Malformed(String),
}

fn display_ids(ids: &[FactId]) -> String {
    ids.iter()
        .map(FactId::as_str)
        .collect::<Vec<_>>()
        .join(" -> ")
}

/// Facts and the derivations between them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "GraphData", into = "GraphData")]
pub struct FactGraph {
    nodes: BTreeMap<FactId, Node>,
}

impl FactGraph {
    /// An empty graph.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of facts.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// True when the graph has no facts.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Marks `fact` as given, adding it if needed. Idempotent. Returns its id.
    ///
    /// # Errors
    /// [`GraphError::InvalidFact`] if the fact is ill-formed.
    pub fn assume(&mut self, fact: Fact) -> Result<FactId, GraphError> {
        let fact = fact.checked()?;
        let id = fact.id();
        self.nodes
            .entry(id.clone())
            .or_insert_with(|| Node {
                fact,
                given: false,
                derivations: Vec::new(),
            })
            .given = true;
        Ok(id)
    }

    /// Adds `conclusion` (if absent) with one derivation by `rule` from `premises`. Premises
    /// are sorted and deduplicated. Adding the same derivation twice changes nothing.
    ///
    /// # Errors
    /// * [`GraphError::UnknownPremise`] if a premise is not in the graph yet.
    /// * [`GraphError::CircularSupport`] if the conclusion is among the premises or any premise
    ///   already depends on it, directly or transitively. The graph is left unchanged.
    /// * [`GraphError::BadRule`], [`GraphError::InvalidFact`].
    pub fn derive(
        &mut self,
        conclusion: Fact,
        rule: impl Into<String>,
        premises: impl IntoIterator<Item = FactId>,
    ) -> Result<FactId, GraphError> {
        let rule = rule.into();
        if rule.is_empty() || rule.chars().any(char::is_control) {
            return Err(GraphError::BadRule);
        }
        let fact = conclusion.checked()?;
        let id = fact.id();
        let premises: Vec<FactId> = premises
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if let Some(missing) = premises
            .iter()
            .find(|p| **p != id && !self.nodes.contains_key(*p))
        {
            return Err(GraphError::UnknownPremise(missing.clone()));
        }
        if premises.contains(&id) {
            return Err(GraphError::CircularSupport {
                cycle: vec![id.clone(), id],
            });
        }
        if self.nodes.contains_key(&id) {
            if let Some(path) = self.dependency_path(&premises, &id) {
                let mut cycle = vec![id];
                cycle.extend(path);
                return Err(GraphError::CircularSupport { cycle });
            }
        }
        let derivation = Derivation {
            id: DerivationId::compute(&id, &rule, &premises),
            rule,
            premises,
        };
        let node = self.nodes.entry(id.clone()).or_insert_with(|| Node {
            fact,
            given: false,
            derivations: Vec::new(),
        });
        if !node.derivations.iter().any(|d| d.id == derivation.id) {
            node.derivations.push(derivation);
            node.derivations
                .sort_by(|a, b| (&a.rule, &a.premises).cmp(&(&b.rule, &b.premises)));
        }
        Ok(id)
    }

    /// The fact with this id.
    pub fn fact(&self, id: &FactId) -> Option<&Fact> {
        self.nodes.get(id).map(|n| &n.fact)
    }

    /// True if the fact is given (an assumption).
    pub fn is_given(&self, id: &FactId) -> bool {
        self.nodes.get(id).is_some_and(|n| n.given)
    }

    /// The alternative derivations of a fact, ordered by rule then premises.
    pub fn derivations(&self, id: &FactId) -> &[Derivation] {
        self.nodes.get(id).map_or(&[], |n| n.derivations.as_slice())
    }

    /// All fact ids in ascending order.
    pub fn ids(&self) -> impl Iterator<Item = &FactId> {
        self.nodes.keys()
    }

    /// The given facts in ascending id order.
    pub fn assumptions(&self) -> impl Iterator<Item = &FactId> {
        self.nodes.iter().filter(|(_, n)| n.given).map(|(id, _)| id)
    }

    /// Ids supported when the `disabled` assumptions are switched off (all other assumptions
    /// stay on). A disabled fact can still be supported by a derivation.
    ///
    /// # Errors
    /// [`GraphError::NotAssumed`] if a disabled id is not an assumption.
    pub fn supported_without(&self, disabled: &[FactId]) -> Result<BTreeSet<FactId>, GraphError> {
        let off = self.check_disabled(disabled)?;
        let mut supported = BTreeSet::new();
        for id in self.topological_order() {
            let node = &self.nodes[&id];
            let on = (node.given && !off.contains(&id))
                || node
                    .derivations
                    .iter()
                    .any(|d| d.premises.iter().all(|p| supported.contains(p)));
            if on {
                supported.insert(id);
            }
        }
        Ok(supported)
    }

    /// Ids supported with every assumption on.
    pub fn supported(&self) -> BTreeSet<FactId> {
        self.supported_without(&[]).unwrap_or_default()
    }

    /// The facts that stop being supported when the `disabled` assumptions are switched off,
    /// ascending. A fact with a surviving alternative derivation is not lost.
    ///
    /// # Errors
    /// [`GraphError::NotAssumed`] if a disabled id is not an assumption.
    pub fn lost_without(&self, disabled: &[FactId]) -> Result<Vec<FactId>, GraphError> {
        let after = self.supported_without(disabled)?;
        Ok(self.supported().difference(&after).cloned().collect())
    }

    /// Explains `target` with every assumption on. See [`FactGraph::explain_without`].
    ///
    /// # Errors
    /// [`GraphError::UnknownFact`].
    pub fn explain(&self, target: &FactId) -> Result<Explanation, GraphError> {
        self.explain_without(target, &[])
    }

    /// Explains `target` assuming the `disabled` assumptions are off.
    ///
    /// The explanation lists each fact in the target's proof closure **once**, premises before
    /// conclusions, with every alternative derivation (supported or not) and exact premise
    /// step numbers. A diamond (two derivations sharing a premise) therefore repeats nothing.
    /// Order is deterministic: children are visited by fact description then id.
    ///
    /// # Errors
    /// [`GraphError::UnknownFact`], [`GraphError::NotAssumed`].
    pub fn explain_without(
        &self,
        target: &FactId,
        disabled: &[FactId],
    ) -> Result<Explanation, GraphError> {
        if !self.nodes.contains_key(target) {
            return Err(GraphError::UnknownFact(target.clone()));
        }
        let supported = self.supported_without(disabled)?;
        let off = self.check_disabled(disabled)?;

        // Iterative post-order over distinct premises, children in a stable order.
        let mut order: Vec<FactId> = Vec::new();
        let mut visited: BTreeSet<FactId> = BTreeSet::new();
        visited.insert(target.clone());
        let mut stack: Vec<(FactId, Vec<FactId>, usize)> =
            vec![(target.clone(), self.children(target), 0)];
        while let Some((id, children, next)) = stack.last_mut() {
            if let Some(child) = children.get(*next).cloned() {
                *next += 1;
                if visited.insert(child.clone()) {
                    let grandchildren = self.children(&child);
                    stack.push((child, grandchildren, 0));
                }
            } else {
                order.push(id.clone());
                stack.pop();
            }
        }

        let number: BTreeMap<&FactId, usize> = order
            .iter()
            .enumerate()
            .map(|(i, id)| (id, i + 1))
            .collect();
        let steps = order
            .iter()
            .map(|id| {
                let node = &self.nodes[id];
                let mut derivations: Vec<DerivationStep> = node
                    .derivations
                    .iter()
                    .map(|d| {
                        let mut premises: Vec<(usize, FactId)> =
                            d.premises.iter().map(|p| (number[p], p.clone())).collect();
                        premises.sort();
                        DerivationStep {
                            id: d.id.clone(),
                            rule: d.rule.clone(),
                            supported: d.premises.iter().all(|p| supported.contains(p)),
                            premises: premises.into_iter().map(|(_, p)| p).collect(),
                        }
                    })
                    .collect();
                derivations.sort_by(|a, b| (&a.rule, &a.premises).cmp(&(&b.rule, &b.premises)));
                ExplanationStep {
                    number: number[id],
                    fact: id.clone(),
                    description: node.fact.to_string(),
                    given: node.given && !off.contains(id),
                    disabled: node.given && off.contains(id),
                    supported: supported.contains(id),
                    derivations,
                }
            })
            .collect();
        Ok(Explanation {
            target: target.clone(),
            steps,
        })
    }

    fn check_disabled(&self, disabled: &[FactId]) -> Result<BTreeSet<FactId>, GraphError> {
        for id in disabled {
            match self.nodes.get(id) {
                None => return Err(GraphError::UnknownFact(id.clone())),
                Some(n) if !n.given => return Err(GraphError::NotAssumed(id.clone())),
                Some(_) => {}
            }
        }
        Ok(disabled.iter().cloned().collect())
    }

    /// Distinct premises across all derivations, ordered by description then id.
    fn children(&self, id: &FactId) -> Vec<FactId> {
        let set: BTreeSet<&FactId> = self.nodes[id]
            .derivations
            .iter()
            .flat_map(|d| d.premises.iter())
            .collect();
        let mut v: Vec<FactId> = set.into_iter().cloned().collect();
        v.sort_by_cached_key(|p| (self.nodes[p].fact.to_string(), p.clone()));
        v
    }

    /// A path of dependencies from some `from` fact down to `target`, if one exists.
    fn dependency_path(&self, from: &[FactId], target: &FactId) -> Option<Vec<FactId>> {
        let mut parent: BTreeMap<FactId, Option<FactId>> = BTreeMap::new();
        let mut stack: Vec<FactId> = Vec::new();
        for f in from.iter().rev() {
            if parent.insert(f.clone(), None).is_none() {
                stack.push(f.clone());
            }
        }
        while let Some(current) = stack.pop() {
            if &current == target {
                let mut path = vec![current.clone()];
                let mut at = current;
                while let Some(Some(p)) = parent.get(&at) {
                    path.push(p.clone());
                    at = p.clone();
                }
                path.reverse();
                return Some(path);
            }
            let Some(node) = self.nodes.get(&current) else {
                continue;
            };
            for p in node
                .derivations
                .iter()
                .flat_map(|d| d.premises.iter())
                .rev()
            {
                if !parent.contains_key(p) {
                    parent.insert(p.clone(), Some(current.clone()));
                    stack.push(p.clone());
                }
            }
        }
        None
    }

    /// Premises before conclusions; ties by id. Complete only for acyclic graphs (which every
    /// constructed graph is).
    pub(crate) fn topological_order(&self) -> Vec<FactId> {
        let mut waiting: BTreeMap<&FactId, usize> = BTreeMap::new();
        let mut dependents: BTreeMap<&FactId, Vec<&FactId>> = BTreeMap::new();
        for (id, node) in &self.nodes {
            let deps: BTreeSet<&FactId> = node
                .derivations
                .iter()
                .flat_map(|d| d.premises.iter())
                .collect();
            waiting.insert(id, deps.len());
            for d in deps {
                dependents.entry(d).or_default().push(id);
            }
        }
        let mut ready: BTreeSet<&FactId> = waiting
            .iter()
            .filter(|(_, n)| **n == 0)
            .map(|(id, _)| *id)
            .collect();
        let mut out = Vec::with_capacity(self.nodes.len());
        while let Some(id) = ready.pop_first() {
            out.push(id.clone());
            for dep in dependents.get(id).into_iter().flatten() {
                let n = waiting.get_mut(dep).expect("dependent is a node");
                *n -= 1;
                if *n == 0 {
                    ready.insert(dep);
                }
            }
        }
        out
    }
}

/// One fact in an [`Explanation`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExplanationStep {
    /// 1-based position; premises always have smaller numbers than conclusions.
    pub number: usize,
    /// The fact.
    pub fact: FactId,
    /// Human-readable description of the fact.
    pub description: String,
    /// The fact is an active assumption.
    pub given: bool,
    /// The fact is an assumption that was switched off for this explanation.
    pub disabled: bool,
    /// The fact is supported under this explanation's assumptions.
    pub supported: bool,
    /// Every recorded derivation, supported or not.
    pub derivations: Vec<DerivationStep>,
}

/// One derivation inside an [`ExplanationStep`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DerivationStep {
    /// The derivation id.
    pub id: DerivationId,
    /// The rule.
    pub rule: String,
    /// Exact premise ids, in step order.
    pub premises: Vec<FactId>,
    /// Every premise is supported.
    pub supported: bool,
}

/// A deterministic, duplicate-free proof closure for one fact.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Explanation {
    /// The explained fact; the last step.
    pub target: FactId,
    /// Steps, premises first.
    pub steps: Vec<ExplanationStep>,
}

impl Explanation {
    /// Plain-text rendering, identical for identical graphs.
    pub fn render(&self) -> String {
        let number: BTreeMap<&FactId, usize> =
            self.steps.iter().map(|s| (&s.fact, s.number)).collect();
        let mut out = String::new();
        for s in &self.steps {
            let status = if s.supported {
                "supported"
            } else {
                "UNSUPPORTED"
            };
            let origin = match (s.given, s.disabled) {
                (true, _) => "given",
                (false, true) => "assumption disabled",
                (false, false) => "derived",
            };
            let _ = writeln!(out, "[{}] {} ({origin}, {status})", s.number, s.description);
            for d in &s.derivations {
                let premises: Vec<String> = d
                    .premises
                    .iter()
                    .map(|p| format!("[{}]", number[p]))
                    .collect();
                let note = if d.supported { "" } else { " (unsupported)" };
                let _ = writeln!(
                    out,
                    "      via `{}` from {}{note}",
                    d.rule,
                    if premises.is_empty() {
                        "nothing".to_owned()
                    } else {
                        premises.join(", ")
                    }
                );
            }
        }
        out
    }
}

#[derive(Serialize, Deserialize)]
struct GraphData {
    schema: String,
    facts: Vec<NodeData>,
}

#[derive(Serialize, Deserialize)]
struct NodeData {
    id: FactId,
    fact: Fact,
    #[serde(default)]
    given: bool,
    #[serde(default)]
    derivations: Vec<Derivation>,
}

impl From<FactGraph> for GraphData {
    fn from(graph: FactGraph) -> Self {
        GraphData {
            schema: GRAPH_SCHEMA.to_owned(),
            facts: graph
                .nodes
                .into_iter()
                .map(|(id, n)| NodeData {
                    id,
                    fact: n.fact,
                    given: n.given,
                    derivations: n.derivations,
                })
                .collect(),
        }
    }
}

impl TryFrom<GraphData> for FactGraph {
    type Error = GraphError;

    fn try_from(data: GraphData) -> Result<Self, GraphError> {
        if data.schema != GRAPH_SCHEMA {
            return Err(GraphError::Malformed(format!(
                "unsupported schema `{}`",
                data.schema
            )));
        }
        let mut nodes: BTreeMap<FactId, Node> = BTreeMap::new();
        for n in data.facts {
            let fact = n.fact.checked()?;
            if fact.id() != n.id {
                return Err(GraphError::Malformed(format!(
                    "id {} does not match its fact",
                    n.id
                )));
            }
            let mut derivations: Vec<Derivation> = Vec::new();
            for d in n.derivations {
                let premises: Vec<FactId> = d
                    .premises
                    .iter()
                    .cloned()
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
                if premises != d.premises
                    || DerivationId::compute(&n.id, &d.rule, &premises) != d.id
                {
                    return Err(GraphError::Malformed(format!(
                        "derivation {} does not match its conclusion, rule and premises",
                        d.id
                    )));
                }
                if d.rule.is_empty() || d.rule.chars().any(char::is_control) {
                    return Err(GraphError::BadRule);
                }
                if !derivations.iter().any(|e| e.id == d.id) {
                    derivations.push(d);
                }
            }
            derivations.sort_by(|a, b| (&a.rule, &a.premises).cmp(&(&b.rule, &b.premises)));
            let node = Node {
                fact,
                given: n.given,
                derivations,
            };
            if nodes.insert(n.id.clone(), node).is_some() {
                return Err(GraphError::Malformed(format!("duplicate fact {}", n.id)));
            }
        }
        for node in nodes.values() {
            for p in node.derivations.iter().flat_map(|d| &d.premises) {
                if !nodes.contains_key(p) {
                    return Err(GraphError::UnknownPremise(p.clone()));
                }
            }
        }
        let graph = FactGraph { nodes };
        let ordered: BTreeSet<FactId> = graph.topological_order().into_iter().collect();
        if ordered.len() != graph.nodes.len() {
            let cycle = graph
                .nodes
                .keys()
                .filter(|id| !ordered.contains(*id))
                .cloned()
                .collect();
            return Err(GraphError::CircularSupport { cycle });
        }
        Ok(graph)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nn(c: &str) -> Fact {
        Fact::not_null("t", c).build().unwrap()
    }

    fn derivation(conclusion: &Fact, rule: &str, premise: &Fact) -> Derivation {
        let premises = vec![premise.id()];
        Derivation {
            id: DerivationId::compute(&conclusion.id(), rule, &premises),
            rule: rule.to_owned(),
            premises,
        }
    }

    fn node(fact: &Fact, given: bool, derivations: Vec<Derivation>) -> NodeData {
        NodeData {
            id: fact.id(),
            fact: fact.clone(),
            given,
            derivations,
        }
    }

    #[test]
    fn loading_a_consistent_but_circular_graph_is_refused() {
        let (x, y) = (nn("x"), nn("y"));
        let data = GraphData {
            schema: GRAPH_SCHEMA.to_owned(),
            facts: vec![
                node(&x, true, vec![derivation(&x, "r", &y)]),
                node(&y, false, vec![derivation(&y, "r", &x)]),
            ],
        };
        let err = FactGraph::try_from(data).unwrap_err();
        assert!(matches!(err, GraphError::CircularSupport { ref cycle } if cycle.len() == 2));
    }

    #[test]
    fn loading_a_self_supporting_fact_is_refused() {
        let x = nn("x");
        let data = GraphData {
            schema: GRAPH_SCHEMA.to_owned(),
            facts: vec![node(&x, true, vec![derivation(&x, "r", &x)])],
        };
        assert!(matches!(
            FactGraph::try_from(data),
            Err(GraphError::CircularSupport { .. })
        ));
    }

    #[test]
    fn loading_an_acyclic_graph_works() {
        let (x, y) = (nn("x"), nn("y"));
        let data = GraphData {
            schema: GRAPH_SCHEMA.to_owned(),
            facts: vec![
                node(&y, false, vec![derivation(&y, "r", &x)]),
                node(&x, true, vec![]),
            ],
        };
        let g = FactGraph::try_from(data).unwrap();
        assert!(g.supported().contains(&y.id()));
    }
}
