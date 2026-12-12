//! `UNION ALL` (and `UNION DISTINCT`).
//!
//! | Fact | Across the union |
//! | --- | --- |
//! | non-null | every branch has it (intersection) |
//! | row predicate | the **disjunction** of the branches' conditions; every branch needs one |
//! | unique | every branch is unique **and** the branches are provably disjoint on the key |
//! | inclusion, union as child | every branch has the same inclusion (set inclusion only: counts add) |
//! | inclusion, union as parent | **one** branch is enough: the union contains the branch |
//! | functional dependency | not carried: equal determinants in different branches can disagree |
//!
//! Disjoint branches can still contain duplicates *inside* a branch, so disjointness alone
//! proves nothing about uniqueness, and neither does uniqueness of each branch.

use std::collections::{BTreeMap, BTreeSet};

use crate::consistency::satisfiability;
use crate::fact::{
    Fact, InclusionFact, InclusionMultiplicity, Matching, NotNullFact, RowPredicateFact, Scope,
    UniqueFact, UnknownHandling,
};
use crate::ident::{Column, FactId, Relation};
use crate::predicate::Predicate;
use crate::propagation::remap::{conjunction, conjuncts, Carry, ColumnMap, RowEffect};
use crate::propagation::rule::{DropReason, InputFact, Outcome, PropagationRule};
use crate::propagation::step::{Step, UnionStep};

/// Most branches whose pairwise disjointness is checked. Past this, uniqueness is not claimed.
const MAX_DISJOINTNESS_BRANCHES: usize = 16;
/// Most candidate keys examined.
const MAX_KEY_CANDIDATES: usize = 64;
/// Most discriminating columns tried to extend a key.
const MAX_DISCRIMINATORS: usize = 8;

/// Carries facts across a [`UnionStep`]. See the module documentation for the rules.
///
/// Rule names: `union/not_null`, `union/row_predicate_disjunction`, `union/unique_disjoint`,
/// `union/inclusion_all_branches`, `union/inclusion_into_branch`, `union/distinct`.
#[derive(Clone, Copy, Debug, Default)]
pub struct UnionRule;

impl PropagationRule for UnionRule {
    fn name(&self) -> &'static str {
        "union"
    }

    fn handles(&self, step: &Step) -> bool {
        matches!(step, Step::Union(_))
    }

    fn propagate(&self, step: &Step, inputs: &[InputFact], out: &mut Outcome) {
        let Step::Union(u) = step else { return };
        if let Some(problem) = validate(u) {
            for f in inputs {
                out.drop_fact(f.id.clone(), DropReason::InvalidStep, problem.clone());
            }
            return;
        }
        Union::new(u, inputs).run(out);
    }
}

fn validate(u: &UnionStep) -> Option<String> {
    if u.branches.is_empty() {
        return Some("a union needs at least one branch".to_owned());
    }
    let mut seen = BTreeSet::new();
    for b in &u.branches {
        if b.columns.len() != u.columns.len() {
            return Some(format!(
                "branch `{}` supplies {} columns for {} output columns",
                b.relation,
                b.columns.len(),
                u.columns.len()
            ));
        }
        if b.relation == u.output {
            return Some("a branch reads the union's own output".to_owned());
        }
        if !seen.insert(&b.relation) {
            return Some(format!(
                "branch relation `{}` occurs twice; give each branch its own relation",
                b.relation
            ));
        }
    }
    let mut names = BTreeSet::new();
    if !u.columns.iter().all(|c| names.insert(c)) {
        return Some("output column names repeat".to_owned());
    }
    None
}

struct Union<'a> {
    step: &'a UnionStep,
    inputs: &'a [InputFact],
    maps: Vec<ColumnMap>,
    branch_of: BTreeMap<&'a Relation, usize>,
    /// Reasons recorded for facts the union could not carry.
    reasons: BTreeMap<FactId, (DropReason, String)>,
}

fn is_unscoped(scope: &Scope) -> bool {
    scope.filter.is_always()
}

impl<'a> Union<'a> {
    fn new(step: &'a UnionStep, inputs: &'a [InputFact]) -> Self {
        let maps = step
            .branches
            .iter()
            .map(|b| {
                ColumnMap::from_pairs(
                    b.columns.iter().cloned().zip(step.columns.iter().cloned()),
                    "is not selected by the union",
                )
            })
            .collect();
        let branch_of = step
            .branches
            .iter()
            .enumerate()
            .map(|(i, b)| (&b.relation, i))
            .collect();
        Self {
            step,
            inputs,
            maps,
            branch_of,
            reasons: BTreeMap::new(),
        }
    }

    fn why(&mut self, id: &FactId, reason: DropReason, detail: impl Into<String>) {
        self.reasons
            .entry(id.clone())
            .or_insert((reason, detail.into()));
    }

    fn run(mut self, out: &mut Outcome) {
        if self.step.branches.len() == 1 {
            // A single branch is a renaming of that branch.
            let carry = Carry {
                input: &self.step.branches[0].relation,
                output: &self.step.output,
                map: &self.maps[0],
                effect: RowEffect::OneToOne,
                rule: "union",
            };
            for f in self.inputs {
                carry.carry(&f.id, &f.fact, out);
            }
        } else {
            self.not_null(out);
            self.row_predicates(out);
            self.uniques(out);
            self.inclusions(out);
            self.classify_the_rest();
            for f in self.inputs {
                if out.is_consumed(&f.id) {
                    continue;
                }
                if let Some((reason, detail)) = self.reasons.get(&f.id) {
                    out.drop_fact(f.id.clone(), *reason, detail.clone());
                }
            }
        }
        if self.step.distinct && !self.step.columns.is_empty() {
            out.derive(
                Fact::Unique(UniqueFact {
                    scope: Scope::all(self.step.output.clone()),
                    columns: self.step.columns.clone(),
                    matching: Matching::NullSafe,
                }),
                "union/distinct",
                [],
            );
        }
    }

    fn not_null(&mut self, out: &mut Outcome) {
        // output column -> per branch the fact that makes it non-null there
        let mut have: Vec<BTreeMap<Column, FactId>> =
            vec![BTreeMap::new(); self.step.branches.len()];
        for f in self.inputs {
            let Fact::NotNull(n) = &f.fact else { continue };
            let Some(&k) = self.branch_of.get(&n.scope.relation) else {
                continue;
            };
            if !is_unscoped(&n.scope) {
                self.why(
                    &f.id,
                    DropReason::ScopeNotCarried,
                    "a scoped fact would need the same scope in every branch",
                );
                continue;
            }
            match self.maps[k].aliases(&n.column) {
                Ok(aliases) => {
                    for a in aliases {
                        have[k].entry(a).or_insert_with(|| f.id.clone());
                    }
                }
                Err(miss) => self.why(&f.id, miss.reason, miss.detail),
            }
        }
        for c in &self.step.columns {
            let ids: Option<Vec<FactId>> = have.iter().map(|h| h.get(c).cloned()).collect();
            if let Some(ids) = ids {
                out.derive(
                    Fact::NotNull(NotNullFact {
                        scope: Scope::all(self.step.output.clone()),
                        column: c.clone(),
                    }),
                    "union/not_null",
                    ids,
                );
            }
        }
        for f in self.inputs {
            if matches!(f.fact, Fact::NotNull(_)) && !out.is_consumed(&f.id) {
                self.why(
                    &f.id,
                    DropReason::BranchMissing,
                    "another branch does not guarantee the column is non-null",
                );
            }
        }
    }

    /// Per branch: (fact, mapped conjuncts, unknown handling) of its unscoped row predicates.
    fn branch_conditions(&mut self) -> Vec<Vec<(FactId, Vec<Predicate>, UnknownHandling)>> {
        let mut per: Vec<Vec<(FactId, Vec<Predicate>, UnknownHandling)>> =
            vec![Vec::new(); self.step.branches.len()];
        for f in self.inputs {
            let Fact::RowPredicate(p) = &f.fact else {
                continue;
            };
            let Some(&k) = self.branch_of.get(&p.scope.relation) else {
                continue;
            };
            if !is_unscoped(&p.scope) {
                self.why(
                    &f.id,
                    DropReason::ScopeNotCarried,
                    "a scoped fact would need the same scope in every branch",
                );
                continue;
            }
            let mut kept = Vec::new();
            let mut first_miss = None;
            for c in conjuncts(&p.predicate) {
                match self.maps[k].predicate(&c) {
                    Ok(m) => kept.push(m.normalized()),
                    Err(miss) => {
                        first_miss.get_or_insert(miss);
                    }
                }
            }
            if kept.is_empty() {
                if let Some(miss) = first_miss {
                    self.why(&f.id, miss.reason, miss.detail);
                }
            } else {
                per[k].push((f.id.clone(), kept, p.unknown));
            }
        }
        per
    }

    fn row_predicates(&mut self, out: &mut Outcome) {
        let per = self.branch_conditions();
        if per.iter().all(|b| !b.is_empty()) {
            let mut disjuncts: Vec<Predicate> = Vec::new();
            let mut premises = Vec::new();
            let mut unknown = UnknownHandling::Violates;
            for facts in &per {
                let mut parts: Vec<Predicate> = Vec::new();
                for (id, kept, u) in facts {
                    premises.push(id.clone());
                    if *u == UnknownHandling::Permitted {
                        unknown = UnknownHandling::Permitted;
                    }
                    for p in kept {
                        if !parts.contains(p) {
                            parts.push(p.clone());
                        }
                    }
                }
                let d = conjunction(parts);
                if !disjuncts.contains(&d) {
                    disjuncts.push(d);
                }
            }
            let predicate = if disjuncts.len() == 1 {
                disjuncts.remove(0)
            } else {
                Predicate::Or {
                    operands: disjuncts,
                }
            };
            out.derive(
                Fact::RowPredicate(RowPredicateFact {
                    scope: Scope::all(self.step.output.clone()),
                    predicate,
                    unknown,
                }),
                "union/row_predicate_disjunction",
                premises,
            );
        }
        for facts in &per {
            for (id, _, _) in facts {
                if !out.is_consumed(id) {
                    self.why(
                        id,
                        DropReason::BranchMissing,
                        "another branch has no row condition, so the disjunction would be TRUE",
                    );
                }
            }
        }
    }

    fn uniques(&mut self, out: &mut Outcome) {
        let n = self.step.branches.len();
        // Per branch: (id, branch columns, matching)
        let mut per: Vec<Vec<(FactId, &UniqueFact)>> = vec![Vec::new(); n];
        for f in self.inputs {
            let Fact::Unique(u) = &f.fact else { continue };
            let Some(&k) = self.branch_of.get(&u.scope.relation) else {
                continue;
            };
            if !is_unscoped(&u.scope) {
                self.why(
                    &f.id,
                    DropReason::ScopeNotCarried,
                    "a scoped fact would need the same scope in every branch",
                );
                continue;
            }
            if u.columns.iter().all(|c| self.maps[k].aliases(c).is_ok()) {
                per[k].push((f.id.clone(), u));
            } else if let Some(miss) = u.columns.iter().find_map(|c| self.maps[k].aliases(c).err())
            {
                self.why(&f.id, miss.reason, miss.detail);
            }
        }

        // Candidate keys: the image of any branch's unique fact.
        let mut candidates: BTreeSet<Vec<Column>> = BTreeSet::new();
        for (k, facts) in per.iter().enumerate() {
            for (_, u) in facts {
                let mut image: Vec<Column> = u
                    .columns
                    .iter()
                    .filter_map(|c| self.maps[k].first(c).ok())
                    .collect();
                image.sort();
                image.dedup();
                candidates.insert(image);
            }
        }
        let conditions = self.disjointness_parts();
        // A partitioned key: a branch key plus a column the branches are told apart by
        // (`unique(shard, id)` when each shard is unique on `id` and filters `shard`).
        let discriminators: BTreeSet<Column> = conditions
            .iter()
            .flatten()
            .flat_map(|(p, _)| p.columns())
            .collect();
        let base: Vec<Vec<Column>> = candidates.iter().cloned().collect();
        for key in base {
            for d in discriminators.iter().take(MAX_DISCRIMINATORS) {
                if !key.contains(d) {
                    let mut extended = key.clone();
                    extended.push(d.clone());
                    extended.sort();
                    candidates.insert(extended);
                }
            }
        }
        let mut emitted: BTreeSet<Vec<Column>> = BTreeSet::new();
        for key in candidates.into_iter().take(MAX_KEY_CANDIDATES) {
            let key_set: BTreeSet<&Column> = key.iter().collect();
            // For every branch, a unique fact whose columns (some alias each) lie inside the key:
            // a superset of a key is a key.
            let mut chosen: Vec<&(FactId, &UniqueFact)> = Vec::new();
            for (k, facts) in per.iter().enumerate() {
                let pick = facts.iter().find(|(_, u)| {
                    u.columns.iter().all(|c| {
                        self.maps[k]
                            .aliases(c)
                            .map(|a| a.iter().any(|x| key_set.contains(x)))
                            .unwrap_or(false)
                    })
                });
                match pick {
                    Some(p) => chosen.push(p),
                    None => break,
                }
            }
            if chosen.len() != n {
                for (k, facts) in per.iter().enumerate() {
                    for (id, u) in facts {
                        if u.columns.iter().all(|c| {
                            self.maps[k]
                                .aliases(c)
                                .is_ok_and(|a| a.iter().any(|x| key_set.contains(x)))
                        }) {
                            self.why(
                                id,
                                DropReason::BranchMissing,
                                "another branch has no unique key inside this key",
                            );
                        }
                    }
                }
                continue;
            }
            let matching = if chosen.iter().all(|(_, u)| u.matching == Matching::NullSafe) {
                Matching::NullSafe
            } else {
                Matching::Sql
            };
            let mut premises: Vec<FactId> = chosen.iter().map(|(id, _)| id.clone()).collect();
            match self.pairwise_disjoint(&key_set, &conditions) {
                Ok(used) => {
                    premises.extend(used);
                    if emitted.insert(key.clone()) {
                        out.derive(
                            Fact::Unique(UniqueFact {
                                scope: Scope::all(self.step.output.clone()),
                                columns: key.clone(),
                                matching,
                            }),
                            "union/unique_disjoint",
                            premises,
                        );
                    }
                }
                Err(detail) => {
                    for (id, _) in &chosen {
                        self.why(id, DropReason::BranchesNotDisjoint, detail.clone());
                    }
                }
            }
        }
        // Whatever stayed unconsumed without a reason is a branch fact no candidate completed.
        for facts in &per {
            for (id, _) in facts {
                if !out.is_consumed(id) {
                    self.why(
                        id,
                        DropReason::BranchMissing,
                        "not every branch is unique on this key",
                    );
                }
            }
        }
    }

    /// Per branch, the conjuncts of its unscoped, `TRUE`-required row predicates mapped to
    /// output names, with the fact each came from.
    fn disjointness_parts(&self) -> Vec<Vec<(Predicate, FactId)>> {
        let mut per: Vec<Vec<(Predicate, FactId)>> = vec![Vec::new(); self.step.branches.len()];
        for f in self.inputs {
            let Fact::RowPredicate(p) = &f.fact else {
                continue;
            };
            if p.unknown != UnknownHandling::Violates || !is_unscoped(&p.scope) {
                continue;
            }
            let Some(&k) = self.branch_of.get(&p.scope.relation) else {
                continue;
            };
            for c in conjuncts(&p.predicate) {
                if let Ok(m) = self.maps[k].predicate(&c) {
                    per[k].push((m.normalized(), f.id.clone()));
                }
            }
        }
        per
    }

    /// Every pair of branches has contradictory conditions **on the key columns alone**.
    ///
    /// Restricting to the key is essential: two branches that differ in a non-key column
    /// (`kind = 'a'` against `kind = 'b'` with key `id`) can still hold the same key value.
    fn pairwise_disjoint(
        &self,
        key: &BTreeSet<&Column>,
        parts: &[Vec<(Predicate, FactId)>],
    ) -> Result<Vec<FactId>, String> {
        let n = parts.len();
        if n > MAX_DISJOINTNESS_BRANCHES {
            return Err(format!(
                "more than {MAX_DISJOINTNESS_BRANCHES} branches: disjointness is not checked"
            ));
        }
        let on_key = |b: &Vec<(Predicate, FactId)>| -> Vec<(Predicate, FactId)> {
            b.iter()
                .filter(|(p, _)| p.columns().iter().all(|c| key.contains(c)))
                .cloned()
                .collect()
        };
        let restricted: Vec<Vec<(Predicate, FactId)>> = parts.iter().map(on_key).collect();
        let mut used = BTreeSet::new();
        for i in 0..n {
            for j in (i + 1)..n {
                let all: Vec<Predicate> = restricted[i]
                    .iter()
                    .chain(restricted[j].iter())
                    .map(|(p, _)| p.clone())
                    .collect();
                let disjoint = !all.is_empty()
                    && satisfiability(&Predicate::And { operands: all }).is_impossible();
                if !disjoint {
                    return Err(format!(
                        "branches `{}` and `{}` are not provably disjoint on the key columns: no \
                         pair of their row conditions on those columns contradicts",
                        self.step.branches[i].relation, self.step.branches[j].relation
                    ));
                }
                used.extend(restricted[i].iter().map(|(_, id)| id.clone()));
                used.extend(restricted[j].iter().map(|(_, id)| id.clone()));
            }
        }
        Ok(used.into_iter().collect())
    }

    fn inclusions(&mut self, out: &mut Outcome) {
        let n = self.step.branches.len();
        type Key = (Vec<(Column, Column)>, Scope, Scope, Matching);
        let mut child_side: Vec<BTreeMap<Key, FactId>> = vec![BTreeMap::new(); n];
        for f in self.inputs {
            let Fact::Inclusion(inc) = &f.fact else {
                continue;
            };
            let child_branch = self.branch_of.get(&inc.child.relation).copied();
            let parent_branch = self.branch_of.get(&inc.parent.relation).copied();
            if child_branch.is_none() && parent_branch.is_none() {
                continue;
            }
            // Parent side: the union contains every branch, so a child inside a branch is
            // inside the union. Counts only grow, so bag containment survives too.
            if let Some(k) = parent_branch {
                self.parent_in_branch(f, inc, k, out);
            }
            // Child side: gather per-branch keys; combine below.
            if let Some(k) = child_branch {
                match self.child_key(inc, k) {
                    Ok(key) => {
                        child_side[k].entry(key).or_insert_with(|| f.id.clone());
                    }
                    Err(miss) => {
                        if parent_branch.is_none() || !out.is_consumed(&f.id) {
                            self.why(&f.id, miss.reason, miss.detail);
                        }
                    }
                }
            }
        }
        // A child-side inclusion holds for the union when every branch has the same one.
        let first: Vec<(Key, FactId)> = child_side[0]
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (key, _) in first {
            let ids: Option<Vec<FactId>> =
                child_side.iter().map(|m| m.get(&key).cloned()).collect();
            let Some(ids) = ids else { continue };
            let (pairs, parent, child_filter_scope, matching) = key;
            let (child_cols, parent_cols): (Vec<Column>, Vec<Column>) = pairs.into_iter().unzip();
            out.derive(
                Fact::Inclusion(InclusionFact {
                    child: child_filter_scope,
                    child_columns: child_cols,
                    parent,
                    parent_columns: parent_cols,
                    matching,
                    // Counts add across branches; only the set inclusion survives.
                    multiplicity: InclusionMultiplicity::Set,
                }),
                "union/inclusion_all_branches",
                ids,
            );
        }
        for f in self.inputs {
            if matches!(f.fact, Fact::Inclusion(_)) && !out.is_consumed(&f.id) {
                self.why(
                    &f.id,
                    DropReason::BranchMissing,
                    "not every branch has this inclusion into the same parent",
                );
            }
        }
    }

    fn parent_in_branch(
        &mut self,
        f: &InputFact,
        inc: &InclusionFact,
        k: usize,
        out: &mut Outcome,
    ) {
        let map = &self.maps[k];
        let result = map
            .scope(&inc.parent, &self.step.output)
            .and_then(|scope| Ok((scope, map.alias_product(&inc.parent_columns)?)));
        match result {
            Ok((scope, products)) => {
                // `UNION DISTINCT` collapses duplicates, which can undercount a tuple: set only.
                let multiplicity = if self.step.distinct {
                    InclusionMultiplicity::Set
                } else {
                    inc.multiplicity
                };
                for parent_columns in products {
                    out.derive(
                        Fact::Inclusion(InclusionFact {
                            child: inc.child.clone(),
                            child_columns: inc.child_columns.clone(),
                            parent: scope.clone(),
                            parent_columns,
                            matching: inc.matching,
                            multiplicity,
                        }),
                        "union/inclusion_into_branch",
                        [f.id.clone()],
                    );
                }
            }
            Err(miss) => self.why(&f.id, miss.reason, miss.detail),
        }
    }

    #[allow(clippy::type_complexity)]
    fn child_key(
        &self,
        inc: &InclusionFact,
        k: usize,
    ) -> Result<(Vec<(Column, Column)>, Scope, Scope, Matching), crate::propagation::remap::Miss>
    {
        let map = &self.maps[k];
        let child_scope = map.scope(&inc.child, &self.step.output)?;
        let mut pairs: Vec<(Column, Column)> = Vec::new();
        for (c, p) in inc.child_columns.iter().zip(&inc.parent_columns) {
            pairs.push((map.first(c)?, p.clone()));
        }
        pairs.sort();
        pairs.dedup();
        Ok((pairs, inc.parent.clone(), child_scope, inc.matching))
    }

    /// Reasons for the facts no union rule handles at all.
    fn classify_the_rest(&mut self) {
        for f in self.inputs {
            match &f.fact {
                Fact::FunctionalDependency(_) => self.why(
                    &f.id,
                    DropReason::NotCarriedByStep,
                    "equal determinants in different branches can have different dependents",
                ),
                Fact::Custom(_) => self.why(
                    &f.id,
                    DropReason::UnknownFactKind,
                    "custom facts have no propagation semantics",
                ),
                Fact::RowPredicate(_) | Fact::Unique(_) | Fact::NotNull(_) | Fact::Inclusion(_) => {
                }
            }
        }
    }
}
