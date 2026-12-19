//! Reference semantics: check a fact against a small in-memory instance.
//!
//! This is the executable specification of [`crate::fact`]. It is intended for tests, fixtures
//! and counterexample replay, not for warehouse-scale data. Violations report relation names,
//! row indexes and a reason; **never row values**, so diagnostics stay free of sensitive data.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::fact::{
    AgreementMode, ColumnAgreementFact, DisjointKeysFact, Fact, FunctionalDependencyFact,
    InclusionFact, InclusionMultiplicity, Matching, NotNullFact, RowPredicateFact, Scope,
    UniqueFact, UnknownHandling,
};
use crate::ident::{Column, FactId, Relation};
use crate::value::{EvalError, Row, Truth, Value};

/// Rows of named relations: a bag per relation, in a caller-defined order.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Instance {
    relations: BTreeMap<Relation, Vec<Row>>,
}

impl Instance {
    /// An empty instance.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the rows of `relation`, replacing earlier rows.
    #[must_use]
    pub fn with_rows(mut self, relation: impl Into<Relation>, rows: Vec<Row>) -> Self {
        self.relations.insert(relation.into(), rows);
        self
    }

    /// The rows of `relation`, if present.
    pub fn rows(&self, relation: &Relation) -> Option<&[Row]> {
        self.relations.get(relation).map(Vec::as_slice)
    }
}

/// Builds a [`Row`] from `(column, value)` pairs.
pub fn row<C: Into<Column>, V: Into<Value>>(cells: impl IntoIterator<Item = (C, V)>) -> Row {
    cells
        .into_iter()
        .map(|(c, v)| (c.into(), v.into()))
        .collect()
}

/// Why a group of rows violates a fact.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViolationReason {
    /// Rows agree on a unique key.
    DuplicateKey,
    /// A row has `NULL` in a non-null column.
    NullValue,
    /// A row fails the row predicate.
    PredicateFailed,
    /// Rows agree on the determinant but not on the dependent columns.
    DependencyConflict,
    /// A child tuple has no matching parent tuple.
    MissingParent,
    /// A child tuple occurs more often than its parent tuple (bag containment).
    ExcessMultiplicity,
    /// A key tuple occurs on both sides of a disjoint-keys fact.
    SharedKey,
    /// A child row of a column agreement is joined to a parent row whose payload differs
    /// (null-safely) from the child's.
    AgreementConflict,
    /// A child row of a [`AgreementMode::LeftJoin`] column agreement matches no in-scope parent
    /// row but has a non-`NULL` payload column (the join would supply `NULL`).
    UnmatchedPayload,
}

/// Rows of one relation that break a fact. Carries indexes, never values.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Violation {
    /// The violated fact.
    pub fact: FactId,
    /// The relation the row indexes refer to.
    pub relation: Relation,
    /// Indexes into the relation's rows, ascending.
    pub rows: Vec<usize>,
    /// What went wrong.
    pub reason: ViolationReason,
}

impl Fact {
    /// Checks the fact against `instance` and returns every violation (empty when it holds).
    ///
    /// # Errors
    /// [`EvalError`] for a missing relation or column, a comparison of mismatched types, or a
    /// [`CustomFact`](crate::CustomFact), which has no reference semantics.
    pub fn check(&self, instance: &Instance) -> Result<Vec<Violation>, EvalError> {
        let id = self.id();
        match self {
            Fact::RowPredicate(f) => check_row_predicate(&id, f, instance),
            Fact::Unique(f) => check_unique(&id, f, instance),
            Fact::NotNull(f) => check_not_null(&id, f, instance),
            Fact::Inclusion(f) => check_inclusion(&id, f, instance),
            Fact::FunctionalDependency(f) => check_fd(&id, f, instance),
            Fact::DisjointKeys(f) => check_disjoint(&id, f, instance),
            Fact::ColumnAgreement(f) => check_agreement(&id, f, instance),
            Fact::Custom(f) => Err(EvalError::UnsupportedKind(f.kind.clone())),
        }
    }

    /// True when [`Fact::check`] finds no violation.
    ///
    /// # Errors
    /// See [`Fact::check`].
    pub fn holds_in(&self, instance: &Instance) -> Result<bool, EvalError> {
        Ok(self.check(instance)?.is_empty())
    }
}

fn in_scope<'a>(instance: &'a Instance, scope: &Scope) -> Result<Vec<(usize, &'a Row)>, EvalError> {
    let rows = instance
        .rows(&scope.relation)
        .ok_or_else(|| EvalError::UnknownRelation(scope.relation.clone()))?;
    let mut out = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        if scope.filter.evaluate(r)? == Truth::True {
            out.push((i, r));
        }
    }
    Ok(out)
}

fn project(row: &Row, columns: &[Column]) -> Result<Vec<Value>, EvalError> {
    columns
        .iter()
        .map(|c| {
            row.get(c)
                .cloned()
                .ok_or_else(|| EvalError::MissingColumn(c.clone()))
        })
        .collect()
}

/// Whether a key tuple takes part in agreement under `matching`.
fn participates(tuple: &[Value], matching: Matching) -> bool {
    matching == Matching::NullSafe || tuple.iter().all(|v| !v.is_null())
}

fn violation(
    id: &FactId,
    relation: &Relation,
    rows: Vec<usize>,
    reason: ViolationReason,
) -> Violation {
    Violation {
        fact: id.clone(),
        relation: relation.clone(),
        rows,
        reason,
    }
}

fn check_row_predicate(
    id: &FactId,
    f: &RowPredicateFact,
    instance: &Instance,
) -> Result<Vec<Violation>, EvalError> {
    let mut bad = Vec::new();
    for (i, r) in in_scope(instance, &f.scope)? {
        let truth = f.predicate.evaluate(r)?;
        let violated = match f.unknown {
            UnknownHandling::Violates => truth != Truth::True,
            UnknownHandling::Permitted => truth == Truth::False,
        };
        if violated {
            bad.push(i);
        }
    }
    Ok(if bad.is_empty() {
        vec![]
    } else {
        vec![violation(
            id,
            &f.scope.relation,
            bad,
            ViolationReason::PredicateFailed,
        )]
    })
}

fn check_not_null(
    id: &FactId,
    f: &NotNullFact,
    instance: &Instance,
) -> Result<Vec<Violation>, EvalError> {
    let mut bad = Vec::new();
    for (i, r) in in_scope(instance, &f.scope)? {
        let v = r
            .get(&f.column)
            .ok_or_else(|| EvalError::MissingColumn(f.column.clone()))?;
        if v.is_null() {
            bad.push(i);
        }
    }
    Ok(if bad.is_empty() {
        vec![]
    } else {
        vec![violation(
            id,
            &f.scope.relation,
            bad,
            ViolationReason::NullValue,
        )]
    })
}

fn check_unique(
    id: &FactId,
    f: &UniqueFact,
    instance: &Instance,
) -> Result<Vec<Violation>, EvalError> {
    let mut groups: BTreeMap<Vec<Value>, Vec<usize>> = BTreeMap::new();
    for (i, r) in in_scope(instance, &f.scope)? {
        let key = project(r, &f.columns)?;
        if participates(&key, f.matching) {
            groups.entry(key).or_default().push(i);
        }
    }
    let mut bad: Vec<usize> = groups
        .into_values()
        .filter(|g| g.len() > 1)
        .flatten()
        .collect();
    bad.sort_unstable();
    Ok(if bad.is_empty() {
        vec![]
    } else {
        vec![violation(
            id,
            &f.scope.relation,
            bad,
            ViolationReason::DuplicateKey,
        )]
    })
}

fn check_fd(
    id: &FactId,
    f: &FunctionalDependencyFact,
    instance: &Instance,
) -> Result<Vec<Violation>, EvalError> {
    let mut groups: BTreeMap<Vec<Value>, Vec<(usize, Vec<Value>)>> = BTreeMap::new();
    for (i, r) in in_scope(instance, &f.scope)? {
        let det = project(r, &f.determinant)?;
        let dep = project(r, &f.dependent)?;
        if participates(&det, f.determinant_matching) {
            groups.entry(det).or_default().push((i, dep));
        }
    }
    let mut bad: Vec<usize> = Vec::new();
    for members in groups.into_values() {
        // Dependent agreement is null-safe: structural equality of `Value`.
        if members.iter().any(|(_, dep)| *dep != members[0].1) {
            bad.extend(members.iter().map(|(i, _)| *i));
        }
    }
    bad.sort_unstable();
    Ok(if bad.is_empty() {
        vec![]
    } else {
        vec![violation(
            id,
            &f.scope.relation,
            bad,
            ViolationReason::DependencyConflict,
        )]
    })
}

/// One violation per side: the in-scope rows whose key also occurs on the other side. When both
/// sides are one relation, each side still gets its own violation.
fn check_disjoint(
    id: &FactId,
    f: &DisjointKeysFact,
    instance: &Instance,
) -> Result<Vec<Violation>, EvalError> {
    let keyed =
        |scope: &Scope, columns: &[Column]| -> Result<Vec<(usize, Vec<Value>)>, EvalError> {
            let mut out = Vec::new();
            for (i, r) in in_scope(instance, scope)? {
                let t = project(r, columns)?;
                if participates(&t, f.matching) {
                    out.push((i, t));
                }
            }
            Ok(out)
        };
    let left = keyed(&f.left, &f.left_columns)?;
    let right = keyed(&f.right, &f.right_columns)?;
    let left_keys: std::collections::BTreeSet<&Vec<Value>> = left.iter().map(|(_, t)| t).collect();
    let right_keys: std::collections::BTreeSet<&Vec<Value>> =
        right.iter().map(|(_, t)| t).collect();
    let mut out = Vec::new();
    for (rows, scope) in [
        (
            left.iter()
                .filter(|(_, t)| right_keys.contains(t))
                .map(|(i, _)| *i)
                .collect::<Vec<usize>>(),
            &f.left,
        ),
        (
            right
                .iter()
                .filter(|(_, t)| left_keys.contains(t))
                .map(|(i, _)| *i)
                .collect(),
            &f.right,
        ),
    ] {
        if !rows.is_empty() {
            out.push(violation(
                id,
                &scope.relation,
                rows,
                ViolationReason::SharedKey,
            ));
        }
    }
    Ok(out)
}

/// The child rows whose joined rows disagree: those with a matched in-scope parent row that
/// differs on a payload column (every matched parent row is compared), and, for a `LEFT JOIN`
/// agreement, those with no match and a non-`NULL` payload column. One violation per reason.
fn check_agreement(
    id: &FactId,
    f: &ColumnAgreementFact,
    instance: &Instance,
) -> Result<Vec<Violation>, EvalError> {
    // SQL `=`: a parent key tuple with a NULL matches nothing.
    let mut parents: BTreeMap<Vec<Value>, Vec<Vec<Value>>> = BTreeMap::new();
    for (_, r) in in_scope(instance, &f.parent)? {
        let key = project(r, &f.parent_keys)?;
        let payload = project(r, &f.parent_columns)?;
        if participates(&key, Matching::Sql) {
            parents.entry(key).or_default().push(payload);
        }
    }
    let (mut conflicts, mut unmatched) = (Vec::new(), Vec::new());
    for (i, r) in in_scope(instance, &f.child)? {
        let key = project(r, &f.child_keys)?;
        let payload = project(r, &f.child_columns)?;
        let matched = if participates(&key, Matching::Sql) {
            parents.get(&key).map(Vec::as_slice).unwrap_or_default()
        } else {
            &[]
        };
        if matched.is_empty() {
            // The outer join supplies NULL for every parent column.
            if f.mode == AgreementMode::LeftJoin && payload.iter().any(|v| !v.is_null()) {
                unmatched.push(i);
            }
        } else if matched.iter().any(|p| *p != payload) {
            // Null-safe agreement is structural equality of `Value`.
            conflicts.push(i);
        }
    }
    let mut out = Vec::new();
    for (rows, reason) in [
        (conflicts, ViolationReason::AgreementConflict),
        (unmatched, ViolationReason::UnmatchedPayload),
    ] {
        if !rows.is_empty() {
            out.push(violation(id, &f.child.relation, rows, reason));
        }
    }
    Ok(out)
}

fn check_inclusion(
    id: &FactId,
    f: &InclusionFact,
    instance: &Instance,
) -> Result<Vec<Violation>, EvalError> {
    let mut parent_counts: BTreeMap<Vec<Value>, usize> = BTreeMap::new();
    for (_, r) in in_scope(instance, &f.parent)? {
        let t = project(r, &f.parent_columns)?;
        if participates(&t, f.matching) {
            *parent_counts.entry(t).or_default() += 1;
        }
    }
    let mut child_groups: BTreeMap<Vec<Value>, Vec<usize>> = BTreeMap::new();
    for (i, r) in in_scope(instance, &f.child)? {
        let t = project(r, &f.child_columns)?;
        if participates(&t, f.matching) {
            child_groups.entry(t).or_default().push(i);
        }
    }
    let (mut missing, mut excess) = (Vec::new(), Vec::new());
    for (tuple, rows) in child_groups {
        let available = parent_counts.get(&tuple).copied().unwrap_or(0);
        if available == 0 {
            missing.extend(rows);
        } else if f.multiplicity == InclusionMultiplicity::Bag && rows.len() > available {
            excess.extend(rows);
        }
    }
    let mut out = Vec::new();
    for (mut rows, reason) in [
        (missing, ViolationReason::MissingParent),
        (excess, ViolationReason::ExcessMultiplicity),
    ] {
        if !rows.is_empty() {
            rows.sort_unstable();
            out.push(violation(id, &f.child.relation, rows, reason));
        }
    }
    Ok(out)
}
