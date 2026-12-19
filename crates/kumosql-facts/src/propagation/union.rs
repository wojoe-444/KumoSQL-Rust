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
use crate::propagation::rule::{DropReason, DroppedFact, InputFact, Outcome, PropagationRule};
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

/// A disjoint-keys fact between branches `i < j`, in union column names.
struct PairFact {
    id: FactId,
    /// Per key position, the union columns into which **both** sides' columns are selected.
    positions: Vec<BTreeSet<Column>>,
    /// The fact's key columns on branch `i`, then on branch `j`.
    columns: [Vec<Column>; 2],
    matching: Matching,
}

/// The premises for one part of a uniqueness argument: under SQL matching, and (when the
/// premises available allow it) under null-safe matching.
struct Support {
    sql: Vec<FactId>,
    null_safe: Option<Vec<FactId>>,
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
        // Per branch: (id, unique fact) of its unscoped unique facts whose columns are selected.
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
        let not_null = self.branch_not_null();
        let pair_facts = self.pair_facts();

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
        // (`unique(shard, id)` when each shard is unique on `id` and filters `shard`, or when a
        // disjoint-keys fact separates the shards on `shard`).
        let mut discriminators: BTreeSet<Column> = conditions
            .iter()
            .flatten()
            .flat_map(|(p, _)| p.columns())
            .collect();
        let mut separating: BTreeSet<Vec<Column>> = BTreeSet::new();
        for facts in pair_facts.values() {
            for p in facts {
                let columns: Vec<Column> = p
                    .positions
                    .iter()
                    .filter_map(|o| o.iter().next().cloned())
                    .collect();
                if columns.len() == 1 {
                    discriminators.extend(columns);
                } else {
                    separating.insert(columns);
                }
            }
        }
        let base: Vec<Vec<Column>> = candidates.iter().cloned().collect();
        for key in base {
            let extensions = discriminators
                .iter()
                .take(MAX_DISCRIMINATORS)
                .map(|d| vec![d.clone()])
                .chain(separating.iter().take(MAX_DISCRIMINATORS).cloned());
            for extra in extensions {
                if !extra.iter().all(|d| key.contains(d)) {
                    let mut extended = key.clone();
                    extended.extend(extra);
                    extended.sort();
                    extended.dedup();
                    candidates.insert(extended);
                }
            }
        }
        let mut emitted: BTreeSet<Vec<Column>> = BTreeSet::new();
        for key in candidates.into_iter().take(MAX_KEY_CANDIDATES) {
            let key_set: BTreeSet<&Column> = key.iter().collect();
            let inside = |k: usize, u: &UniqueFact| {
                u.columns.iter().all(|c| {
                    self.maps[k]
                        .aliases(c)
                        .is_ok_and(|a| a.iter().any(|x| key_set.contains(x)))
                })
            };
            // For every branch, a unique fact whose columns (some alias each) lie inside the
            // key: a superset of a key is a key.
            let mut branches: Vec<Support> = Vec::new();
            for (k, facts) in per.iter().enumerate() {
                let fits: Vec<&(FactId, &UniqueFact)> =
                    facts.iter().filter(|(_, u)| inside(k, u)).collect();
                let Some((first, _)) = fits.first() else {
                    break;
                };
                // Null-safe uniqueness: a null-safe fact, or a SQL one whose columns are never
                // `NULL` in this branch (then the two readings agree).
                let null_safe = fits.iter().find_map(|(id, u)| match u.matching {
                    Matching::NullSafe => Some(vec![id.clone()]),
                    Matching::Sql => {
                        let mut ids = vec![id.clone()];
                        for c in &u.columns {
                            ids.push(not_null[k].get(c)?.clone());
                        }
                        Some(ids)
                    }
                });
                branches.push(Support {
                    sql: vec![first.clone()],
                    null_safe,
                });
            }
            if branches.len() != n {
                let incomplete: Vec<FactId> = per
                    .iter()
                    .enumerate()
                    .flat_map(|(k, facts)| {
                        facts
                            .iter()
                            .filter(move |(_, u)| inside(k, u))
                            .map(|(id, _)| id.clone())
                    })
                    .collect();
                for id in &incomplete {
                    self.why(
                        id,
                        DropReason::BranchMissing,
                        "another branch has no unique key inside this key",
                    );
                }
                continue;
            }
            match self.pairwise_disjoint(&key_set, &conditions, &pair_facts, &not_null) {
                Ok(pairs) => {
                    let parts: Vec<&Support> = branches.iter().chain(pairs.iter()).collect();
                    let null_safe: Option<Vec<FactId>> = parts
                        .iter()
                        .map(|s| s.null_safe.clone())
                        .collect::<Option<Vec<Vec<FactId>>>>()
                        .map(|v| v.concat());
                    let (matching, premises) = match null_safe {
                        Some(ids) => (Matching::NullSafe, ids),
                        None => (
                            Matching::Sql,
                            parts.iter().flat_map(|s| s.sql.iter().cloned()).collect(),
                        ),
                    };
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
                    for b in &branches {
                        for id in &b.sql {
                            self.why(id, DropReason::BranchesNotDisjoint, detail.clone());
                        }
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
        for facts in pair_facts.values() {
            for p in facts {
                if !out.is_consumed(&p.id) {
                    self.why(
                        &p.id,
                        DropReason::BranchMissing,
                        "disjointness alone proves nothing about the union: no key unique in \
                         every branch contains these columns",
                    );
                }
            }
        }
    }

    /// Per branch, its unscoped non-null facts by branch column.
    fn branch_not_null(&self) -> Vec<BTreeMap<Column, FactId>> {
        let mut out: Vec<BTreeMap<Column, FactId>> =
            vec![BTreeMap::new(); self.step.branches.len()];
        for f in self.inputs {
            let Fact::NotNull(nn) = &f.fact else { continue };
            let Some(&k) = self.branch_of.get(&nn.scope.relation) else {
                continue;
            };
            if is_unscoped(&nn.scope) {
                out[k]
                    .entry(nn.column.clone())
                    .or_insert_with(|| f.id.clone());
            }
        }
        out
    }

    /// Disjoint-keys facts between two different branches, keyed by the branch pair `(i, j)`
    /// with `i < j` and mapped to union columns. Each key position must be selected into one
    /// and the same union column on both sides: the union compares rows by output column, so
    /// disjointness of columns that land in different output columns says nothing.
    fn pair_facts(&mut self) -> BTreeMap<(usize, usize), Vec<PairFact>> {
        let mut out: BTreeMap<(usize, usize), Vec<PairFact>> = BTreeMap::new();
        for f in self.inputs {
            let Fact::DisjointKeys(d) = &f.fact else {
                continue;
            };
            let (Some(&a), Some(&b)) = (
                self.branch_of.get(&d.left.relation),
                self.branch_of.get(&d.right.relation),
            ) else {
                self.why(
                    &f.id,
                    DropReason::NotCarriedByStep,
                    "a disjoint-keys fact separates two branches of the union only when both \
                     sides are branches",
                );
                continue;
            };
            if a == b {
                self.why(
                    &f.id,
                    DropReason::NotCarriedByStep,
                    "both sides are the same branch: disjointness inside a branch does not \
                     separate branches",
                );
                continue;
            }
            if !is_unscoped(&d.left) || !is_unscoped(&d.right) {
                self.why(
                    &f.id,
                    DropReason::ScopeNotCarried,
                    "a scoped disjoint-keys fact leaves rows outside its scope unseparated",
                );
                continue;
            }
            let mut positions = Vec::new();
            let mut problem = None;
            for (lc, rc) in d.left_columns.iter().zip(&d.right_columns) {
                match (self.maps[a].aliases(lc), self.maps[b].aliases(rc)) {
                    (Ok(la), Ok(ra)) => {
                        let both: BTreeSet<Column> =
                            la.into_iter().filter(|c| ra.contains(c)).collect();
                        if both.is_empty() {
                            problem = Some((
                                DropReason::BranchesNotDisjoint,
                                "a key position is selected into different union columns in the \
                                 two branches"
                                    .to_owned(),
                            ));
                            break;
                        }
                        positions.push(both);
                    }
                    (Err(miss), _) | (_, Err(miss)) => {
                        problem = Some((
                            miss.reason,
                            format!(
                                "a disjoint key column is dropped by the union, and disjointness \
                                 on the remaining columns does not follow: {}",
                                miss.detail
                            ),
                        ));
                        break;
                    }
                }
            }
            if let Some((reason, detail)) = problem {
                self.why(&f.id, reason, detail);
                continue;
            }
            let (left_columns, right_columns) = if a < b {
                (&d.left_columns, &d.right_columns)
            } else {
                (&d.right_columns, &d.left_columns)
            };
            out.entry((a.min(b), a.max(b))).or_default().push(PairFact {
                id: f.id.clone(),
                positions,
                columns: [left_columns.clone(), right_columns.clone()],
                matching: d.matching,
            });
        }
        out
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

    /// Every pair of branches is separated **on the key columns alone**, by contradictory row
    /// conditions or by a disjoint-keys fact. One [`Support`] per pair.
    ///
    /// Restricting to the key is essential: two branches that differ in a non-key column
    /// (`kind = 'a'` against `kind = 'b'` with key `id`) can still hold the same key value.
    ///
    /// Contradictory `TRUE`-required conditions separate null-safely: a row's key values decide
    /// each condition, `NULL`s included. A disjoint-keys fact separates under its own matching;
    /// a SQL one also separates null-safely when every key column is non-null on both sides.
    fn pairwise_disjoint(
        &self,
        key: &BTreeSet<&Column>,
        parts: &[Vec<(Predicate, FactId)>],
        pair_facts: &BTreeMap<(usize, usize), Vec<PairFact>>,
        not_null: &[BTreeMap<Column, FactId>],
    ) -> Result<Vec<Support>, String> {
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
        let mut out = Vec::new();
        for i in 0..n {
            for j in (i + 1)..n {
                let all: Vec<Predicate> = restricted[i]
                    .iter()
                    .chain(restricted[j].iter())
                    .map(|(p, _)| p.clone())
                    .collect();
                if !all.is_empty()
                    && satisfiability(&Predicate::And { operands: all }).is_impossible()
                {
                    let used: BTreeSet<FactId> = restricted[i]
                        .iter()
                        .chain(restricted[j].iter())
                        .map(|(_, id)| id.clone())
                        .collect();
                    let used: Vec<FactId> = used.into_iter().collect();
                    out.push(Support {
                        sql: used.clone(),
                        null_safe: Some(used),
                    });
                    continue;
                }
                let fits: Vec<&PairFact> = pair_facts
                    .get(&(i, j))
                    .map(|v| {
                        v.iter()
                            .filter(|p| {
                                p.positions
                                    .iter()
                                    .all(|o| o.iter().any(|c| key.contains(c)))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let Some(first) = fits.first() else {
                    return Err(format!(
                        "branches `{}` and `{}` are not provably disjoint on the key columns: no \
                         pair of their row conditions on those columns contradicts, and no \
                         disjoint-keys fact on those columns separates them",
                        self.step.branches[i].relation, self.step.branches[j].relation
                    ));
                };
                let null_safe = fits.iter().find_map(|p| match p.matching {
                    Matching::NullSafe => Some(vec![p.id.clone()]),
                    Matching::Sql => {
                        let mut ids = vec![p.id.clone()];
                        for (side, k) in [(0, i), (1, j)] {
                            for c in &p.columns[side] {
                                ids.push(not_null[k].get(c)?.clone());
                            }
                        }
                        Some(ids)
                    }
                });
                out.push(Support {
                    sql: vec![first.id.clone()],
                    null_safe,
                });
            }
        }
        Ok(out)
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
                Fact::ColumnAgreement(_) => self.why(
                    &f.id,
                    DropReason::NotCarriedByStep,
                    "a column agreement relates two relations and is not carried across a union",
                ),
                Fact::RowPredicate(_)
                | Fact::Unique(_)
                | Fact::NotNull(_)
                | Fact::Inclusion(_)
                | Fact::DisjointKeys(_) => {}
            }
        }
    }
}

/// Whether a union's `UNION ALL` result already has no duplicate rows, so `UNION ALL` and
/// `UNION DISTINCT` return the same bag. See [`union_all_equivalence`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnionAllEquivalence {
    /// No two rows of `UNION ALL` agree null-safely on `key`, a subset of the output columns,
    /// so no two rows are identical and `DISTINCT` removes nothing.
    Proven {
        /// The output columns of the null-safe key.
        key: Vec<Column>,
        /// The exact input facts used: a null-safe key of every branch (or a SQL key with
        /// non-null columns), and the separation of every pair of branches on that key.
        premises: Vec<FactId>,
    },
    /// Not shown from the facts given. Duplicates may exist; keep `DISTINCT`.
    Withheld {
        /// What is missing, in words (structure only, never data).
        detail: String,
        /// Why each input fact the union did not use fell short.
        reasons: Vec<DroppedFact>,
    },
}

/// Decides from `facts` (about the branch relations) whether `UNION ALL` of `step`'s branches
/// equals `UNION DISTINCT` of them, ignoring `step.distinct`.
///
/// Two separate premises are needed, and neither implies the other:
///
/// * **within-branch uniqueness**: every branch is unique on the key under null-safe matching
///   (the reading of `DISTINCT`), or under SQL matching with every key column non-null;
/// * **cross-branch separation** on the same projected key: every pair of branches is told
///   apart on key columns, by contradictory `TRUE`-required row conditions or by a
///   [`DisjointKeysFact`](crate::DisjointKeysFact) whose columns land in the same union columns
///   on both sides. A SQL-matching disjoint-keys fact counts only with non-null key columns:
///   rows with `NULL` keys can occur on both sides and `DISTINCT` would merge them.
///
/// Pure: nothing is recorded. Facts mentioning the union's own output are ignored.
pub fn union_all_equivalence(step: &UnionStep, facts: &[InputFact]) -> UnionAllEquivalence {
    let mut all = step.clone();
    all.distinct = false;
    let inputs: Vec<InputFact> = facts
        .iter()
        .filter(|f| {
            let relations = f.fact.relations();
            relations
                .iter()
                .any(|r| all.branches.iter().any(|b| b.relation == **r))
                && !relations.iter().any(|r| **r == all.output)
        })
        .cloned()
        .collect();
    let mut out = Outcome::new();
    UnionRule.propagate(&Step::Union(all.clone()), &inputs, &mut out);
    let best = out
        .derived()
        .iter()
        .filter_map(|d| match &d.fact {
            Fact::Unique(u)
                if u.scope == Scope::all(all.output.clone())
                    && u.matching == Matching::NullSafe =>
            {
                Some((u.columns.clone(), d.premises.clone()))
            }
            _ => None,
        })
        .min_by(|a, b| (a.1.len(), &a.0).cmp(&(b.1.len(), &b.0)));
    match best {
        Some((key, premises)) => UnionAllEquivalence::Proven { key, premises },
        None => {
            let sql_only = out.derived().iter().any(|d| {
                d.rule == "union/unique_disjoint"
                    && matches!(&d.fact, Fact::Unique(u) if u.matching == Matching::Sql)
            });
            let detail = if sql_only {
                "a key is unique in every branch and separated across branches only under SQL \
                 matching: rows whose key has a NULL can still repeat, so DISTINCT can merge \
                 them; a null-safe premise or non-null key columns are needed"
            } else {
                "no key is both unique within every branch and separated across every pair of \
                 branches"
            };
            let mut reasons: Vec<DroppedFact> = out.dropped().to_vec();
            reasons.sort_by(|a, b| a.fact.cmp(&b.fact));
            reasons.dedup_by(|a, b| a.fact == b.fact);
            UnionAllEquivalence::Withheld {
                detail: detail.to_owned(),
                reasons,
            }
        }
    }
}
