//! Direct contradiction and vacuity detection.
//!
//! This is a **bounded, one-sided** check. It can prove that a set of row constraints has no
//! satisfying row, and it never claims the opposite: [`Satisfiability::NotRefuted`] does not mean
//! the facts are consistent, only that this checker found no direct contradiction.
//!
//! What it reasons about, per column and under SQL's rule that a row passes a filter only when
//! the filter is `TRUE`:
//!
//! * comparisons of a column with a literal (`=`, `<>`, `<`, `<=`, `>`, `>=`, `IS [NOT]
//!   DISTINCT FROM NULL`), `IS [NOT] NULL`, `IN` and `NOT IN` lists, under `AND`, `OR` and
//!   `NOT` (expanded to a bounded number of alternatives);
//! * `INT64` ranges tightened to whole numbers, so `x > 5 AND x < 6` is empty;
//! * a column compared with itself, and a column-to-column comparison next to its complement.
//!
//! It deliberately does **not** reason about: transitive column-to-column order (`a < b`,
//! `b < c`, `c < a`), arithmetic (the predicate language has none), mixed value types in one
//! column (left alone), joint checks beyond pairs across different scopes,
//! row predicates that permit `UNKNOWN`, uniqueness, functional dependencies and
//! custom facts (beyond their scopes), or any data. A complete decision procedure is out of
//! scope; callers that need one run a solver over the same facts.
//!
//! A scope or constraint that no row can satisfy is not necessarily wrong: the fact then holds
//! only because **no row is in scope**. That is a **vacuity**, reported separately from a
//! [`Conflict`], which needs a population known to be nonempty (see
//! [`AdmissionContext::with_nonempty`](crate::AdmissionContext::with_nonempty)).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::fact::{Fact, Matching, Scope, UnknownHandling};
use crate::ident::{Column, FactId};
use crate::predicate::{CmpOp, Predicate, Term};
use crate::value::{Row, Truth, Value};

const MAX_BRANCHES: usize = 256;
const MAX_ENUMERATED: i128 = 64;

/// The verdict of [`satisfiability`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Satisfiability {
    /// No row can make the predicate `TRUE`. `reason` names columns, never values.
    Impossible {
        /// Why.
        reason: String,
    },
    /// The checker found no contradiction. This is not a proof of satisfiability.
    NotRefuted,
}

impl Satisfiability {
    /// True for [`Satisfiability::Impossible`].
    pub fn is_impossible(&self) -> bool {
        matches!(self, Satisfiability::Impossible { .. })
    }
}

/// Decides whether `predicate` can be `TRUE` for some row, as far as this checker can tell.
pub fn satisfiability(predicate: &Predicate) -> Satisfiability {
    let Some(branches) = dnf(predicate, false) else {
        return Satisfiability::NotRefuted;
    };
    check_branches(&branches)
}

fn check_branches(branches: &[Branch]) -> Satisfiability {
    if branches.is_empty() {
        return Satisfiability::Impossible {
            reason: "the condition is constantly FALSE or UNKNOWN".to_owned(),
        };
    }
    let mut first = None;
    for branch in branches {
        match refute(branch) {
            Some(reason) => {
                first.get_or_insert(reason);
            }
            None => return Satisfiability::NotRefuted,
        }
    }
    Satisfiability::Impossible {
        reason: first.unwrap_or_default(),
    }
}

#[derive(Clone, Debug)]
enum Cons {
    IsNull,
    NotNull,
    Cmp(CmpOp, Value),
    In(Vec<Value>),
    NotIn(Vec<Value>),
}

#[derive(Clone, Debug)]
enum Leaf {
    Column(Column, Cons),
    Pair(Predicate),
}

type Branch = Vec<Leaf>;

fn complement(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Eq => CmpOp::Ne,
        CmpOp::Ne => CmpOp::Eq,
        CmpOp::Lt => CmpOp::Ge,
        CmpOp::Ge => CmpOp::Lt,
        CmpOp::Le => CmpOp::Gt,
        CmpOp::Gt => CmpOp::Le,
        CmpOp::NotDistinct => CmpOp::Distinct,
        CmpOp::Distinct => CmpOp::NotDistinct,
    }
}

fn flip(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Le => CmpOp::Ge,
        CmpOp::Ge => CmpOp::Le,
        other => other,
    }
}

fn truth_branches(holds: bool) -> Option<Vec<Branch>> {
    Some(if holds { vec![Vec::new()] } else { Vec::new() })
}

/// Disjunctive normal form of "`p` is TRUE" (`neg` false) or "`p` is FALSE" (`neg` true), with
/// atoms in the form of [`Leaf`]. Empty result: impossible. `None`: too large to expand.
fn dnf(p: &Predicate, neg: bool) -> Option<Vec<Branch>> {
    match p {
        Predicate::True => truth_branches(!neg),
        Predicate::False => truth_branches(neg),
        Predicate::Not { operand } => dnf(operand, !neg),
        Predicate::And { operands } => {
            if neg {
                union(operands, true)
            } else {
                cross(operands, false)
            }
        }
        Predicate::Or { operands } => {
            if neg {
                cross(operands, true)
            } else {
                union(operands, false)
            }
        }
        Predicate::IsNull { term } => match term {
            Term::Column { name } => Some(vec![vec![Leaf::Column(
                name.clone(),
                if neg { Cons::NotNull } else { Cons::IsNull },
            )]]),
            Term::Value { value } => truth_branches(value.is_null() != neg),
            // Whether a sum is NULL depends on two columns at once: no constraint is stated.
            Term::Arith { .. } => unconstrained(),
        },
        Predicate::In { term, values } => in_list(term, values, neg),
        Predicate::Compare { cmp, left, right } => compare(*cmp, left, right, neg, p),
    }
}

fn union(operands: &[Predicate], neg: bool) -> Option<Vec<Branch>> {
    let mut out = Vec::new();
    for op in operands {
        out.extend(dnf(op, neg)?);
        if out.len() > MAX_BRANCHES {
            return None;
        }
    }
    Some(out)
}

fn cross(operands: &[Predicate], neg: bool) -> Option<Vec<Branch>> {
    let mut acc: Vec<Branch> = vec![Vec::new()];
    for op in operands {
        let next = dnf(op, neg)?;
        let size = acc.len() * next.len();
        if size > MAX_BRANCHES {
            return None;
        }
        if next.len() == 1 {
            for branch in &mut acc {
                branch.extend(next[0].iter().cloned());
            }
            continue;
        }
        let mut merged = Vec::with_capacity(size);
        for a in &acc {
            for b in &next {
                let mut branch = a.clone();
                branch.extend(b.iter().cloned());
                merged.push(branch);
            }
        }
        acc = merged;
    }
    Some(acc)
}

/// An atom this checker does not analyse: one branch with no constraint, never refuted.
fn unconstrained() -> Option<Vec<Branch>> {
    Some(vec![Vec::new()])
}

fn in_list(term: &Term, values: &[Value], neg: bool) -> Option<Vec<Branch>> {
    let Term::Column { name } = term else {
        return unconstrained();
    };
    let has_null = values.iter().any(Value::is_null);
    let known: Vec<Value> = values.iter().filter(|v| !v.is_null()).cloned().collect();
    if neg {
        // NOT IN is TRUE only when no list value matches and the list has no NULL.
        if has_null {
            return truth_branches(false);
        }
        Some(vec![vec![Leaf::Column(name.clone(), Cons::NotIn(known))]])
    } else if known.is_empty() {
        truth_branches(false)
    } else {
        Some(vec![vec![Leaf::Column(name.clone(), Cons::In(known))]])
    }
}

fn compare(
    cmp: CmpOp,
    left: &Term,
    right: &Term,
    neg: bool,
    whole: &Predicate,
) -> Option<Vec<Branch>> {
    match (left, right) {
        // Arithmetic is not analysed: the comparison is never refuted.
        (Term::Arith { .. }, _) | (_, Term::Arith { .. }) => unconstrained(),
        (Term::Value { .. }, Term::Value { .. }) => {
            let truth = whole.evaluate(&Row::new()).ok()?;
            let wanted = if neg { Truth::False } else { Truth::True };
            truth_branches(truth == wanted)
        }
        (Term::Column { name }, Term::Value { value }) => col_lit(cmp, name, value, neg),
        (Term::Value { value }, Term::Column { name }) => col_lit(flip(cmp), name, value, neg),
        (Term::Column { name: a }, Term::Column { name: b }) => {
            let op = if neg { complement(cmp) } else { cmp };
            if a == b {
                return match op {
                    CmpOp::Lt | CmpOp::Gt | CmpOp::Ne | CmpOp::Distinct => truth_branches(false),
                    CmpOp::NotDistinct => truth_branches(true),
                    CmpOp::Eq | CmpOp::Le | CmpOp::Ge => {
                        Some(vec![vec![Leaf::Column(a.clone(), Cons::NotNull)]])
                    }
                };
            }
            let pair = Predicate::compare(
                op,
                Term::Column { name: a.clone() },
                Term::Column { name: b.clone() },
            )
            .normalized();
            let mut branch = vec![Leaf::Pair(pair)];
            if !matches!(op, CmpOp::NotDistinct | CmpOp::Distinct) {
                branch.push(Leaf::Column(a.clone(), Cons::NotNull));
                branch.push(Leaf::Column(b.clone(), Cons::NotNull));
            }
            Some(vec![branch])
        }
    }
}

fn col_lit(cmp: CmpOp, column: &Column, value: &Value, neg: bool) -> Option<Vec<Branch>> {
    let leaf = |c: Cons| Some(vec![vec![Leaf::Column(column.clone(), c)]]);
    if value.is_null() {
        // `= NULL` and friends are never TRUE and never FALSE.
        return match cmp {
            CmpOp::NotDistinct => leaf(if neg { Cons::NotNull } else { Cons::IsNull }),
            CmpOp::Distinct => leaf(if neg { Cons::IsNull } else { Cons::NotNull }),
            _ => truth_branches(false),
        };
    }
    let op = if neg { complement(cmp) } else { cmp };
    match op {
        CmpOp::NotDistinct => leaf(Cons::Cmp(CmpOp::Eq, value.clone())),
        // True for NULL as well: nothing to refute.
        CmpOp::Distinct => unconstrained(),
        op => leaf(Cons::Cmp(op, value.clone())),
    }
}

#[derive(Default)]
struct ColState {
    null: bool,
    not_null: bool,
    eq: Option<Value>,
    ne: BTreeSet<Value>,
    inset: Option<BTreeSet<Value>>,
    lower: Option<(Value, bool)>,
    upper: Option<(Value, bool)>,
    kind: Option<&'static str>,
    mixed: bool,
    dead: bool,
}

impl ColState {
    fn note_kind(&mut self, v: &Value) {
        let k = v.type_name();
        match self.kind {
            None => self.kind = Some(k),
            Some(existing) if existing != k => self.mixed = true,
            Some(_) => {}
        }
    }

    fn tighten_lower(&mut self, v: &Value, inclusive: bool) {
        let replace = match &self.lower {
            None => true,
            Some((cur, cur_inc)) => match v.sql_cmp(cur) {
                Ok(std::cmp::Ordering::Greater) => true,
                Ok(std::cmp::Ordering::Equal) => !inclusive && *cur_inc,
                _ => false,
            },
        };
        if replace {
            self.lower = Some((v.clone(), inclusive));
        }
    }

    fn tighten_upper(&mut self, v: &Value, inclusive: bool) {
        let replace = match &self.upper {
            None => true,
            Some((cur, cur_inc)) => match v.sql_cmp(cur) {
                Ok(std::cmp::Ordering::Less) => true,
                Ok(std::cmp::Ordering::Equal) => !inclusive && *cur_inc,
                _ => false,
            },
        };
        if replace {
            self.upper = Some((v.clone(), inclusive));
        }
    }

    fn apply(&mut self, c: &Cons) {
        match c {
            Cons::IsNull => self.null = true,
            Cons::NotNull => self.not_null = true,
            Cons::Cmp(op, v) => {
                self.not_null = true;
                self.note_kind(v);
                match op {
                    CmpOp::Eq => match &self.eq {
                        Some(existing) if existing != v => self.dead = true,
                        _ => self.eq = Some(v.clone()),
                    },
                    CmpOp::Ne => {
                        self.ne.insert(v.clone());
                    }
                    CmpOp::Lt => self.tighten_upper(v, false),
                    CmpOp::Le => self.tighten_upper(v, true),
                    CmpOp::Gt => self.tighten_lower(v, false),
                    CmpOp::Ge => self.tighten_lower(v, true),
                    CmpOp::NotDistinct | CmpOp::Distinct => {}
                }
            }
            Cons::In(values) => {
                self.not_null = true;
                values.iter().for_each(|v| self.note_kind(v));
                let incoming: BTreeSet<Value> = values.iter().cloned().collect();
                self.inset = Some(match self.inset.take() {
                    None => incoming,
                    Some(cur) => cur.intersection(&incoming).cloned().collect(),
                });
            }
            Cons::NotIn(values) => {
                self.not_null = true;
                values.iter().for_each(|v| self.note_kind(v));
                self.ne.extend(values.iter().cloned());
            }
        }
    }

    fn allows(&self, v: &Value) -> bool {
        if self.ne.contains(v) || self.eq.as_ref().is_some_and(|e| e != v) {
            return false;
        }
        if self.inset.as_ref().is_some_and(|s| !s.contains(v)) {
            return false;
        }
        if let Some((lo, inc)) = &self.lower {
            match v.sql_cmp(lo) {
                Ok(std::cmp::Ordering::Less) => return false,
                Ok(std::cmp::Ordering::Equal) if !inc => return false,
                _ => {}
            }
        }
        if let Some((hi, inc)) = &self.upper {
            match v.sql_cmp(hi) {
                Ok(std::cmp::Ordering::Greater) => return false,
                Ok(std::cmp::Ordering::Equal) if !inc => return false,
                _ => {}
            }
        }
        true
    }

    /// Values that could satisfy the column, when they can be listed.
    fn candidates(&self) -> Option<Vec<Value>> {
        if let Some(e) = &self.eq {
            return Some(vec![e.clone()]);
        }
        if let Some(s) = &self.inset {
            return Some(s.iter().cloned().collect());
        }
        match self.kind {
            Some("BOOL") => Some(vec![Value::Bool(false), Value::Bool(true)]),
            Some("INT64") => {
                let lo = match &self.lower {
                    Some((Value::Int(v), inc)) => i128::from(*v) + i128::from(!*inc),
                    _ => i128::from(i64::MIN),
                };
                let hi = match &self.upper {
                    Some((Value::Int(v), inc)) => i128::from(*v) - i128::from(!*inc),
                    _ => i128::from(i64::MAX),
                };
                if hi < lo {
                    return Some(Vec::new());
                }
                if hi - lo >= MAX_ENUMERATED {
                    return None;
                }
                Some(
                    (lo..=hi)
                        .filter_map(|v| i64::try_from(v).ok())
                        .map(Value::Int)
                        .collect(),
                )
            }
            _ => None,
        }
    }

    fn refute(&self, column: &Column) -> Option<String> {
        if self.null && self.not_null {
            return Some(format!("column `{column}` must be both NULL and not NULL"));
        }
        if self.mixed {
            return None;
        }
        if self.dead {
            return Some(format!("column `{column}` must equal two different values"));
        }
        if let Some(c) = self.candidates() {
            if !c.iter().any(|v| self.allows(v)) {
                return Some(format!("column `{column}` has no admissible value"));
            }
            return None;
        }
        if let (Some((lo, lo_inc)), Some((hi, hi_inc))) = (&self.lower, &self.upper) {
            match lo.sql_cmp(hi) {
                Ok(std::cmp::Ordering::Greater) => {
                    return Some(format!("column `{column}` has an empty range"));
                }
                Ok(std::cmp::Ordering::Equal) if !(*lo_inc && *hi_inc) => {
                    return Some(format!("column `{column}` has an empty range"));
                }
                _ => {}
            }
        }
        None
    }
}

/// Why `branch` has no satisfying row, if the checker can show it.
fn refute(branch: &Branch) -> Option<String> {
    let mut columns: BTreeMap<&Column, ColState> = BTreeMap::new();
    let mut pairs: BTreeSet<&Predicate> = BTreeSet::new();
    for leaf in branch {
        match leaf {
            Leaf::Column(c, cons) => columns.entry(c).or_default().apply(cons),
            Leaf::Pair(p) => {
                pairs.insert(p);
            }
        }
    }
    for (column, state) in &columns {
        if let Some(reason) = state.refute(column) {
            return Some(reason);
        }
    }
    for p in &pairs {
        if let Predicate::Compare { cmp, left, right } = p {
            let opposite =
                Predicate::compare(complement(*cmp), left.clone(), right.clone()).normalized();
            if pairs.contains(&opposite) {
                return Some("two column comparisons contradict each other".to_owned());
            }
        }
    }
    None
}

/// The kind of a [`Conflict`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictKind {
    /// One fact requires something no in-scope row can satisfy (an impossible range, `x IS
    /// NULL` under a non-null requirement) while its scope is known to have rows.
    ImpossibleConstraint,
    /// Multiple facts cannot all hold for any row in a known nonempty overlap.
    ContradictoryConstraints,
    /// An inclusion whose parent scope can never contain a row, while child tuples that need a
    /// parent are known to exist.
    EmptyParent,
}

/// Facts that cannot all be true of a nonempty population.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Conflict {
    /// What kind of contradiction.
    pub kind: ConflictKind,
    /// The facts involved, ascending.
    pub facts: Vec<FactId>,
    /// The rows the facts are about (the intersection of their scopes).
    pub scope: Scope,
    /// Structural explanation: columns and facts, never values.
    pub detail: String,
}

/// Facts that hold only because no row is in scope.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Vacuity {
    /// The facts involved, ascending.
    pub facts: Vec<FactId>,
    /// The scope that must be empty for them to hold.
    pub scope: Scope,
    /// Structural explanation.
    pub detail: String,
}

/// The output of [`check_consistency`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsistencyReport {
    /// Contradictions among facts, given a population known to be nonempty.
    pub conflicts: Vec<Conflict>,
    /// Facts that can hold only on an empty population.
    pub vacuities: Vec<Vacuity>,
}

fn normalized_scope(relation: &crate::ident::Relation, filter: Predicate) -> Scope {
    Scope {
        relation: relation.clone(),
        filter: filter.normalized(),
    }
}

fn known_nonempty(nonempty: &BTreeSet<Scope>, scope: &Scope) -> bool {
    nonempty.iter().any(|s| {
        s.relation == scope.relation
            && (scope.filter.is_always() || s.filter.normalized() == scope.filter)
    })
}

struct Constraint {
    id: FactId,
    scope: Scope,
    predicate: Predicate,
}

fn constraint_of(id: &FactId, fact: &Fact) -> Option<Constraint> {
    match fact {
        Fact::RowPredicate(f) if f.unknown == UnknownHandling::Violates => Some(Constraint {
            id: id.clone(),
            scope: f.scope.clone(),
            predicate: f.predicate.clone(),
        }),
        Fact::NotNull(f) => Some(Constraint {
            id: id.clone(),
            scope: f.scope.clone(),
            predicate: Predicate::is_not_null(Term::Column {
                name: f.column.clone(),
            }),
        }),
        _ => None,
    }
}

/// Looks for direct contradictions and vacuous populations among `facts`.
///
/// `nonempty` lists scopes known to contain at least one row. A scope hint matches a fact scope
/// when the relation and the normalized filter are equal; a hint on any scope of a relation also
/// covers an unfiltered scope of that relation. Without a matching hint an impossible
/// constraint is a [`Vacuity`], not a [`Conflict`]. Deterministic: results are sorted.
///
/// Checks connected groups of strong constraints within each exact scope in addition to
/// single facts and pairs. Groups exceeding 256 alternatives contribute no joint proof.
/// Admission separately withholds claims whose joint check exceeded this limit.
pub fn check_consistency<'a>(
    facts: impl IntoIterator<Item = (&'a FactId, &'a Fact)>,
    nonempty: &BTreeSet<Scope>,
) -> ConsistencyReport {
    check_for_admission(facts, nonempty).0
}

// Only proofs belong in the public report. Admission also needs to know
// which claims could not be checked within the expansion budget.
pub(crate) fn check_for_admission<'a>(
    facts: impl IntoIterator<Item = (&'a FactId, &'a Fact)>,
    nonempty: &BTreeSet<Scope>,
) -> (ConsistencyReport, BTreeSet<FactId>) {
    let facts: Vec<(&FactId, &Fact)> = facts.into_iter().collect();
    let mut conflicts: BTreeSet<Conflict> = BTreeSet::new();
    let mut vacuities: BTreeSet<Vacuity> = BTreeSet::new();
    let mut constraints: Vec<Constraint> = Vec::new();
    // Facts whose own scope or constraint is already reported; pairs skip them.
    let mut self_reported: BTreeSet<&FactId> = BTreeSet::new();

    for &(id, fact) in &facts {
        for scope in fact.scopes() {
            if let Satisfiability::Impossible { reason } = satisfiability(&scope.filter) {
                self_reported.insert(id);
                vacuities.insert(Vacuity {
                    facts: vec![id.clone()],
                    scope: normalized_scope(&scope.relation, scope.filter.clone()),
                    detail: format!(
                        "scope of `{}` can contain no row ({reason}), so the fact holds vacuously",
                        scope.relation
                    ),
                });
            }
        }
        if let Fact::Inclusion(f) = fact {
            inclusion_vs_empty_parent(id, f, nonempty, &mut conflicts);
        }
        if let Some(c) = constraint_of(id, fact) {
            if self_reported.contains(id) {
                continue;
            }
            let own = Predicate::all([c.scope.filter.clone(), c.predicate.clone()]);
            if let Satisfiability::Impossible { reason } = satisfiability(&own) {
                self_reported.insert(id);
                let scope = normalized_scope(&c.scope.relation, c.scope.filter.clone());
                if known_nonempty(nonempty, &scope) {
                    conflicts.insert(Conflict {
                        kind: ConflictKind::ImpossibleConstraint,
                        facts: vec![id.clone()],
                        scope,
                        detail: format!(
                            "no row of `{}` can satisfy the constraint ({reason}), yet the scope is nonempty",
                            c.scope.relation
                        ),
                    });
                } else {
                    vacuities.insert(Vacuity {
                        facts: vec![id.clone()],
                        scope,
                        detail: format!(
                            "no row of `{}` can satisfy the constraint ({reason}); the fact holds only if no row is in scope",
                            c.scope.relation
                        ),
                    });
                }
            } else {
                constraints.push(c);
            }
        }
    }

    let mut reported_pairs = BTreeSet::new();
    for (i, a) in constraints.iter().enumerate() {
        for b in &constraints[i + 1..] {
            if a.scope.relation != b.scope.relation || a.id == b.id {
                continue;
            }
            let overlap = Predicate::all([a.scope.filter.clone(), b.scope.filter.clone()]);
            if satisfiability(&overlap).is_impossible() {
                continue; // disjoint scopes: nothing is shared
            }
            let both = Predicate::all([overlap.clone(), a.predicate.clone(), b.predicate.clone()]);
            let Satisfiability::Impossible { reason } = satisfiability(&both) else {
                continue;
            };
            let mut ids = vec![a.id.clone(), b.id.clone()];
            ids.sort();
            reported_pairs.insert(ids.clone());
            let scope = normalized_scope(&a.scope.relation, overlap);
            if known_nonempty(nonempty, &scope) {
                conflicts.insert(Conflict {
                    kind: ConflictKind::ContradictoryConstraints,
                    facts: ids,
                    detail: format!(
                        "no row of `{}` satisfies both constraints together ({reason}), yet the shared scope is nonempty",
                        a.scope.relation
                    ),
                    scope,
                });
            } else {
                vacuities.insert(Vacuity {
                    facts: ids,
                    detail: format!(
                        "no row of `{}` satisfies both constraints together ({reason}); both hold only if no row is in the shared scope",
                        a.scope.relation
                    ),
                    scope,
                });
            }
        }
    }

    let mut exhausted = BTreeSet::new();
    for (scope, terms) in scoped_terms(&constraints) {
        for component in components(&terms) {
            let ids: BTreeSet<_> = component.iter().flat_map(|p| &terms[*p]).cloned().collect();
            let predicate = Predicate::all(component.into_iter().cloned());
            let Some(branches) = dnf(&predicate, false) else {
                if ids.is_empty() {
                    // A filter-only component governs the entire scope.
                    exhausted.extend(terms.values().flatten().cloned());
                } else {
                    exhausted.extend(ids);
                }
                continue;
            };
            if ids.is_empty() {
                continue;
            }
            let Satisfiability::Impossible { reason } = check_branches(&branches) else {
                continue;
            };
            let facts: Vec<_> = ids.into_iter().collect();
            if reported_pairs.contains(&facts) {
                continue;
            }
            let detail = format!(
                "no row of {} satisfies these constraints together ({reason})",
                scope.relation
            );
            if known_nonempty(nonempty, &scope) {
                conflicts.insert(Conflict {
                    kind: if facts.len() == 1 {
                        ConflictKind::ImpossibleConstraint
                    } else {
                        ConflictKind::ContradictoryConstraints
                    },
                    facts,
                    detail,
                    scope: scope.clone(),
                });
            } else {
                vacuities.insert(Vacuity {
                    facts,
                    detail,
                    scope: scope.clone(),
                });
            }
        }
    }
    (
        ConsistencyReport {
            conflicts: conflicts.into_iter().collect(),
            vacuities: vacuities.into_iter().collect(),
        },
        exhausted,
    )
}

// Checked AND edges only regroup terms. Deduplicate before expansion so
// redundant conjunctions cannot spend budget or join independent columns.
// Scope filters participate in connectivity without adding fact owners.
type Owners = BTreeMap<Predicate, BTreeSet<FactId>>;

fn scoped_terms(constraints: &[Constraint]) -> BTreeMap<Scope, Owners> {
    let mut scopes = BTreeMap::new();
    for c in constraints {
        let terms = scopes.entry(c.scope.clone()).or_insert_with(|| {
            let mut terms = Owners::new();
            for p in conjuncts(&c.scope.filter) {
                terms.entry(p.clone()).or_default();
            }
            terms
        });
        for p in conjuncts(&c.predicate) {
            terms.entry(p.clone()).or_default().insert(c.id.clone());
        }
    }
    scopes
}

fn conjuncts(p: &Predicate) -> &[Predicate] {
    match p {
        Predicate::And { operands } => operands,
        _ => std::slice::from_ref(p),
    }
}

// Traverse the term/column incidence graph once, keeping OR intact.
fn components(terms: &Owners) -> Vec<Vec<&Predicate>> {
    let mut index = BTreeMap::<Column, Vec<&Predicate>>::new();
    for p in terms.keys() {
        for column in p.columns() {
            index.entry(column).or_default().push(p);
        }
    }
    let mut seen = BTreeSet::new();
    let mut groups = Vec::new();
    for p in terms.keys() {
        if !seen.insert(p) {
            continue;
        }
        let mut group = vec![p];
        let mut i = 0;
        while i < group.len() {
            for column in group[i].columns() {
                if let Some(neighbors) = index.remove(&column) {
                    group.extend(neighbors.into_iter().filter(|q| seen.insert(*q)));
                }
            }
            i += 1;
        }
        groups.push(group);
    }
    groups
}

fn inclusion_vs_empty_parent(
    id: &FactId,
    f: &crate::fact::InclusionFact,
    nonempty: &BTreeSet<Scope>,
    conflicts: &mut BTreeSet<Conflict>,
) {
    if !satisfiability(&f.parent.filter).is_impossible() {
        return;
    }
    let child = normalized_scope(&f.child.relation, f.child.filter.clone());
    if satisfiability(&child.filter).is_impossible() || !known_nonempty(nonempty, &child) {
        return;
    }
    // Under SQL matching a child tuple with a NULL needs no parent, so the contradiction needs
    // every child column known non-null in the child scope (or null-safe matching).
    let needs_parent = f.matching == Matching::NullSafe
        || f.child_columns.iter().all(|c| {
            satisfiability(&Predicate::all([
                f.child.filter.clone(),
                Predicate::is_null(Term::Column { name: c.clone() }),
            ]))
            .is_impossible()
        });
    if needs_parent {
        conflicts.insert(Conflict {
            kind: ConflictKind::EmptyParent,
            facts: vec![id.clone()],
            scope: child,
            detail: format!(
                "child `{}` has rows that need a parent, but parent scope of `{}` can contain no row",
                f.child.relation, f.parent.relation
            ),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::predicate::{col, lit};

    fn imp(p: &Predicate) -> bool {
        satisfiability(p).is_impossible()
    }

    #[test]
    fn ranges() {
        assert!(imp(
            &Predicate::gt(col("x"), lit(5)).and(Predicate::lt(col("x"), lit(3)))
        ));
        assert!(imp(
            &Predicate::gt(col("x"), lit(5)).and(Predicate::lt(col("x"), lit(6)))
        ));
        assert!(!imp(
            &Predicate::ge(col("x"), lit(5)).and(Predicate::le(col("x"), lit(5)))
        ));
        assert!(imp(
            &Predicate::gt(col("x"), lit(5)).and(Predicate::le(col("x"), lit(5)))
        ));
        assert!(imp(&Predicate::all([
            Predicate::ge(col("x"), lit(1)),
            Predicate::le(col("x"), lit(2)),
            Predicate::ne(col("x"), lit(1)),
            Predicate::ne(col("x"), lit(2)),
        ])));
        assert!(imp(&Predicate::gt(col("x"), lit(i64::MAX))));
    }

    #[test]
    fn nulls_and_lists() {
        assert!(imp(
            &Predicate::is_null(col("x")).and(Predicate::eq(col("x"), lit(1)))
        ));
        assert!(imp(&Predicate::eq(col("x"), Value::Null)));
        assert!(imp(
            &Predicate::in_list(col("x"), [1, 2]).and(Predicate::in_list(col("x"), [3]))
        ));
        assert!(imp(&Predicate::in_list(col("x"), [1])
            .negate()
            .and(Predicate::eq(col("x"), lit(1)))));
        // NOT IN with a NULL in the list is never TRUE.
        assert!(imp(&Predicate::In {
            term: col("x"),
            values: vec![Value::Int(1), Value::Null]
        }
        .negate()));
        assert!(!imp(
            &Predicate::is_null(col("x")).or(Predicate::eq(col("x"), lit(1)))
        ));
    }

    #[test]
    fn disjunctions_need_every_branch_refuted() {
        let a = Predicate::eq(col("x"), lit(1)).and(Predicate::eq(col("x"), lit(2)));
        let b = Predicate::eq(col("y"), lit(1)).and(Predicate::eq(col("y"), lit(2)));
        assert!(imp(&a.clone().or(b.clone())));
        assert!(!imp(&a.or(Predicate::eq(col("y"), lit(1)))));
    }

    #[test]
    fn column_comparisons() {
        assert!(imp(&Predicate::lt(col("a"), col("a"))));
        assert!(imp(
            &Predicate::lt(col("a"), col("b")).and(Predicate::ge(col("a"), col("b")))
        ));
        assert!(!imp(
            &Predicate::lt(col("a"), col("b")).and(Predicate::le(col("a"), col("b")))
        ));
        assert!(imp(
            &Predicate::lt(col("a"), col("b")).and(Predicate::is_null(col("a")))
        ));
    }

    #[test]
    fn unanalysed_shapes_are_not_refuted() {
        // Mixed types in a column are left alone rather than guessed at.
        assert!(!imp(
            &Predicate::eq(col("x"), lit(1)).and(Predicate::eq(col("x"), lit("a")))
        ));
        // Transitive column order is outside the checker.
        assert!(!imp(&Predicate::all([
            Predicate::lt(col("a"), col("b")),
            Predicate::lt(col("b"), col("c")),
            Predicate::lt(col("c"), col("a")),
        ])));
    }
}
