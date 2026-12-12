//! Independent checks for a deliberately small subset of propagation.
//! No rule registry or search results can establish an inference by themselves.

use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest, Sha256};

use super::{ColumnSource, DerivationRecord, PropagationPlan, PropagationReport, Step};
use crate::admission::admit_replayed;
use crate::{
    AdmissionContext, AdmissionReport, CmpOp, Column, DerivationId, EvidenceTable, Fact, FactGraph,
    Predicate, Scope, SelectionPolicy, Term, UnknownHandling,
};

impl PropagationPlan {
    pub(super) fn fingerprint(&self) -> Option<String> {
        let mut digest = Sha256::new();
        digest.update(b"kumosql-facts/filter-project/v3\0");
        digest.update(serde_json::to_vec(self).ok()?);
        Some(hex::encode(digest.finalize()))
    }

    // Reconstruct row guarantees for consistency and joint failures independently
    // of both serialized artifacts. These claims can only veto support.
    pub(crate) fn conflict_exports(
        &self,
        mut known: BTreeMap<Scope, BTreeSet<Column>>,
        mut accept: impl FnMut(Fact) -> bool,
    ) {
        let (order, skipped) = self.schedule();
        if !skipped.is_empty() {
            return;
        }
        for i in order {
            let Some(t) = Transform::check(&self.steps[i]) else {
                continue;
            };
            let mut columns = BTreeSet::new();
            if let Some(p) = t.predicate {
                if !p.is_always() {
                    if let Ok(f) = Fact::row_predicate(t.output.relation.clone(), p.clone()).build()
                    {
                        if accept(f) {
                            // A same-scope edge can extract a non-null test
                            // exposed by normalization of the WHERE fact.
                            let normalized = p.normalized();
                            columns.extend(
                                normalized
                                    .columns()
                                    .into_iter()
                                    .filter(|c| rejects_null(&normalized, c)),
                            );
                        }
                    }
                }
                columns.extend(p.columns().into_iter().filter(|c| rejects_null(p, c)));
                if let Some(input) = known.get(&t.input) {
                    columns.extend(input.iter().cloned());
                }
            } else if let Some(input) = known.get(&t.input) {
                for (dest, src) in t.sources {
                    if input.contains(src) {
                        columns.insert(dest.clone());
                    }
                }
            }
            for c in columns {
                if let Ok(f) = Fact::not_null(t.output.relation.clone(), c.clone()).build() {
                    if accept(f) {
                        known.entry(t.output.clone()).or_default().insert(c);
                    }
                }
            }
        }
    }
}

impl PropagationReport {
    /// Admit with additional checks against an independently trusted, resolved plan.
    ///
    /// Supply the actual current plan, never one taken on trust from the proof producer.
    /// Supply trusted evidence for this proof and include the fact for each qualifying
    /// input or applicable failure in the graph. An unresolved ID excludes all claims
    /// because its scope is unknown. Evidence on a non-given fact can veto support
    /// or require a vacuity assumption, but cannot establish the fact.
    /// A missing or stale fingerprint, cycle or ambiguous producer disables replay.
    /// Only exact filters and direct projections of all-row keys and non-null
    /// facts, plus simple filter guarantees, are supported. Other edges still
    /// need independent support under ordinary [`crate::admit`] rules.
    pub fn admit_with_plan(
        &self,
        plan: &PropagationPlan,
        graph: &FactGraph,
        evidence: &EvidenceTable,
        policy: SelectionPolicy,
        ctx: &AdmissionContext,
    ) -> AdmissionReport {
        admit_replayed(
            graph,
            evidence,
            policy,
            ctx,
            self.replay(plan, graph),
            Some(plan),
        )
    }

    fn replay(&self, plan: &PropagationPlan, graph: &FactGraph) -> BTreeSet<DerivationId> {
        let mut verified = BTreeSet::new();
        if self.plan_fingerprint.is_none() || self.plan_fingerprint != plan.fingerprint() {
            return verified;
        }
        let (order, skipped) = plan.schedule();
        if !skipped.is_empty() || !self.skipped.is_empty() || order.len() != self.steps.len() {
            return verified;
        }
        for (i, report) in order.into_iter().zip(&self.steps) {
            let step = &plan.steps[i];
            if step.output() != &report.output
                || step.kind_name() != report.step
                || report.rule != report.step
            {
                continue;
            }
            let Some(transform) = Transform::check(step) else {
                continue;
            };
            for record in &report.derived {
                let Some(edge) = graph
                    .derivations(&record.fact)
                    .iter()
                    .find(|d| d.rule == record.rule && d.premises == record.premises)
                else {
                    continue;
                };
                if transform.establishes(graph, record) {
                    verified.insert(edge.id.clone());
                }
            }
        }
        verified
    }
}

fn invalid_name(name: &str) -> bool {
    name.trim().is_empty() || name.chars().any(char::is_control)
}

struct Transform<'a> {
    input: Scope,
    output: Scope,
    predicate: Option<&'a Predicate>,
    // Reverse the projection to check the proposed conclusion against its premise.
    sources: BTreeMap<&'a Column, &'a Column>,
}

impl<'a> Transform<'a> {
    fn check(step: &'a Step) -> Option<Self> {
        let mut sources = BTreeMap::new();
        let (input, predicate) = match step {
            Step::Filter(f) if f.complete && f.deduplicate.is_none() => {
                Fact::row_predicate(f.input.clone(), f.predicate.clone())
                    .build()
                    .ok()?;
                (&f.input, Some(&f.predicate))
            }
            Step::Project(p) if !p.columns.is_empty() => {
                for binding in &p.columns {
                    let ColumnSource::Column { name } = &binding.source else {
                        return None;
                    };
                    if invalid_name(name.as_str())
                        || invalid_name(binding.output.as_str())
                        || sources.insert(&binding.output, name).is_some()
                    {
                        return None;
                    }
                }
                (&p.input, None)
            }
            _ => return None,
        };
        if input == step.output()
            || invalid_name(input.as_str())
            || invalid_name(step.output().as_str())
        {
            return None;
        }
        Some(Self {
            input: Scope::all(input.clone()),
            output: Scope::all(step.output().clone()),
            predicate,
            sources,
        })
    }

    fn source<'b>(&'b self, output: &'b Column) -> Option<&'b Column> {
        if self.predicate.is_some() {
            Some(output)
        } else {
            self.sources.get(output).copied()
        }
    }

    fn establishes(&self, graph: &FactGraph, record: &DerivationRecord) -> bool {
        let Some(goal) = graph.fact(&record.fact) else {
            return false;
        };
        let rule = record.rule.as_str();
        let premise = match record.premises.as_slice() {
            [] => {
                return match (self.predicate, rule, goal) {
                    (Some(p), "filter/where_not_null", Fact::NotNull(f)) => {
                        f.scope == self.output && rejects_null(p, &f.column)
                    }
                    (Some(p), "filter/where", Fact::RowPredicate(f)) => {
                        f.scope == self.output
                            && f.unknown == UnknownHandling::Violates
                            && !p.is_always()
                            && f.predicate == p.normalized()
                    }
                    _ => false,
                }
            }
            [id] => graph.fact(id),
            _ => return false,
        };
        let family = if self.predicate.is_some() {
            "filter"
        } else {
            "project"
        };
        match (premise, goal) {
            (Some(Fact::NotNull(a)), Fact::NotNull(b)) => {
                rule.split_once('/') == Some((family, "not_null"))
                    && a.scope == self.input
                    && b.scope == self.output
                    && self.source(&b.column) == Some(&a.column)
            }
            (Some(Fact::Unique(a)), Fact::Unique(b)) => {
                if rule.split_once('/') != Some((family, "unique"))
                    || a.scope != self.input
                    || b.scope != self.output
                    || a.matching != b.matching
                    || a.columns.len() != b.columns.len()
                {
                    return false;
                }
                let mut key = a.columns.iter().collect::<BTreeSet<_>>();
                b.columns
                    .iter()
                    .all(|c| self.source(c).is_some_and(|src| key.remove(src)))
            }
            _ => false,
        }
    }
}

// Only strict comparisons and explicit IS NOT NULL tests in positive conjunctions.
fn rejects_null(p: &Predicate, column: &Column) -> bool {
    let reads = |t: &Term| matches!(t, Term::Column { name } if name == column);
    match p {
        Predicate::Compare {
            cmp: CmpOp::Eq | CmpOp::Ne | CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge,
            left,
            right,
        } => reads(left) || reads(right),
        Predicate::Not { operand } => {
            matches!(operand.as_ref(), Predicate::IsNull { term } if reads(term))
        }
        Predicate::And { operands } => operands.iter().any(|p| rejects_null(p, column)),
        _ => false,
    }
}
