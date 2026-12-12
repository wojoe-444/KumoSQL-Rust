//! What a join concludes: facts about the output, each with exact premises, and the input facts
//! that stop.
//!
//! Everything here is derived from a [`JoinAnalysis`]; nothing re-decides what the analysis
//! decided. The soundness argument for each rule is next to it.

use std::collections::BTreeSet;

use crate::fact::{
    Fact, FunctionalDependencyFact, InclusionFact, InclusionMultiplicity, Matching, NotNullFact,
    RowPredicateFact, Scope, UniqueFact, UnknownHandling,
};
use crate::ident::{Column, FactId};
use crate::predicate::{col, Predicate};
use crate::propagation::remap::{conjunction, conjuncts, Miss};
use crate::propagation::rule::{DerivedFact, DropReason, DroppedFact, InputFact};
use crate::propagation::step::JoinKind;
use crate::value::{Row, Truth, Value};

use super::analysis::{join_columns, JoinAnalysis, Side};

/// Everything a join concludes and drops.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Conclusions {
    /// Facts about the output (and about the inputs, for facts whose other side moved), each with
    /// the rule and the exact premises.
    pub derived: Vec<DerivedFact>,
    /// Input facts that did not flow, each with the reason. A fact that is a premise of some
    /// conclusion is not listed.
    pub dropped: Vec<DroppedFact>,
}

pub(crate) fn conclude(a: &JoinAnalysis) -> Conclusions {
    let mut b = Builder {
        a,
        derived: Vec::new(),
        dropped: Vec::new(),
    };
    b.input_facts();
    b.rows_preserved();
    b.matched();
    b.pair_keys();
    b.finish()
}

struct Builder<'a> {
    a: &'a JoinAnalysis,
    derived: Vec<DerivedFact>,
    dropped: Vec<DroppedFact>,
}

/// How a fact about an input behaves in rows that carry no row of that input.
enum Extended {
    /// No such rows exist (premises: the facts that say so).
    Never(Vec<FactId>),
    /// Such rows exist but the scope filter is not `TRUE` on them, so they are out of scope.
    OutOfScope,
    /// Such rows exist and may be in scope: the column is non-`NULL` exactly on matched rows.
    Guard(Column),
}

fn excludes_null_row(filter: &Predicate) -> bool {
    let row: Row = filter
        .columns()
        .into_iter()
        .map(|c| (c, Value::Null))
        .collect();
    matches!(filter.evaluate(&row), Ok(Truth::False) | Ok(Truth::Unknown))
}

fn miss(reason: DropReason, detail: impl Into<String>) -> Miss {
    Miss {
        reason,
        detail: detail.into(),
    }
}

impl Builder<'_> {
    fn push(&mut self, fact: Fact, rule: &str, premises: impl IntoIterator<Item = FactId>) {
        let premises: BTreeSet<FactId> = premises.into_iter().collect();
        if premises.contains(&fact.id()) {
            return;
        }
        self.derived.push(DerivedFact {
            fact,
            rule: rule.to_owned(),
            premises: premises.into_iter().collect(),
        });
    }

    fn finish(self) -> Conclusions {
        let mut derived: Vec<DerivedFact> = Vec::new();
        for d in self.derived {
            if !derived
                .iter()
                .any(|e| e.fact.id() == d.fact.id() && e.rule == d.rule && e.premises == d.premises)
            {
                derived.push(d);
            }
        }
        let consumed: BTreeSet<FactId> = derived
            .iter()
            .flat_map(|d| d.premises.iter().cloned())
            .collect();
        let mut dropped: Vec<DroppedFact> = Vec::new();
        for d in self.dropped {
            if !consumed.contains(&d.fact) && !dropped.iter().any(|e| e.fact == d.fact) {
                dropped.push(d);
            }
        }
        Conclusions { derived, dropped }
    }

    fn ext_mode(&self, x: Side, filter: &Predicate) -> Result<Extended, Miss> {
        if let Some(support) = self.a.never_extended(x) {
            return Ok(Extended::Never(support.to_vec()));
        }
        if excludes_null_row(filter) {
            return Ok(Extended::OutOfScope);
        }
        match self.a.guard_column(x) {
            Some(g) => Ok(Extended::Guard(g)),
            None => Err(miss(
                DropReason::JoinNullExtension,
                format!(
                    "output rows can carry NULL in place of a row of `{}` and no equated column of it is selected unchanged to tell them apart",
                    self.a.relation(x)
                ),
            )),
        }
    }

    // ------------------------------------------------------------ facts about the inputs

    fn input_facts(&mut self) {
        let a = self.a;
        let facts: Vec<InputFact> = a.facts.clone();
        for f in &facts {
            let mut first: Option<Miss> = None;
            let mut derived_any = false;
            for side in [Side::Left, Side::Right] {
                if !f.fact.relations().iter().any(|r| **r == *a.relation(side)) {
                    continue;
                }
                let before = self.derived.len();
                if let Err(m) = self.carry(side, f) {
                    first.get_or_insert(m);
                }
                derived_any |= self.derived.len() > before;
            }
            if !derived_any {
                let m = first.unwrap_or_else(|| {
                    miss(
                        DropReason::NotCarried,
                        "no join rule carried this fact".to_owned(),
                    )
                });
                self.dropped.push(DroppedFact {
                    fact: f.id.clone(),
                    reason: m.reason,
                    detail: m.detail,
                });
            }
        }
    }

    fn carry(&mut self, x: Side, f: &InputFact) -> Result<(), Miss> {
        let a = self.a;
        let rel = a.relation(x).clone();
        if !a.side(x).appears_in_output {
            // The fact can still be a premise of a conclusion about the other input.
            return Err(miss(
                DropReason::JoinInputAbsent,
                format!(
                    "`{rel}` is the right input of a {} join and supplies no output column",
                    a.step.kind.name()
                ),
            ));
        }
        match &f.fact {
            Fact::RowPredicate(rp) if rp.scope.relation == rel => self.row_predicate(x, &f.id, rp),
            Fact::Unique(u) if u.scope.relation == rel => self.unique(x, &f.id, u),
            Fact::NotNull(nn) if nn.scope.relation == rel => self.not_null(x, &f.id, nn),
            Fact::FunctionalDependency(fd) if fd.scope.relation == rel => {
                self.functional_dependency(x, &f.id, fd)
            }
            Fact::Inclusion(inc) if inc.child.relation == rel || inc.parent.relation == rel => {
                self.inclusion(x, &f.id, inc)
            }
            Fact::Custom(_) => Err(miss(
                DropReason::UnknownFactKind,
                "custom facts have no propagation semantics",
            )),
            other => Err(miss(
                DropReason::UnknownFactKind,
                format!(
                    "fact kind `{}` is not handled by the join rule",
                    other.kind_name()
                ),
            )),
        }
    }

    fn row_predicate(&mut self, x: Side, id: &FactId, f: &RowPredicateFact) -> Result<(), Miss> {
        let a = self.a;
        let map = &a.maps[x.index()];
        let scope = map.scope(&f.scope, &a.step.output)?;
        let mut kept = Vec::new();
        let mut first_miss = None;
        for c in conjuncts(&f.predicate) {
            match map.predicate(&c) {
                Ok(m) => kept.push(m),
                Err(m) => {
                    first_miss.get_or_insert(m);
                }
            }
        }
        if kept.is_empty() {
            return Err(
                first_miss.unwrap_or_else(|| miss(DropReason::Trivial, "the condition is TRUE"))
            );
        }
        let predicate = conjunction(kept);
        match self.ext_mode(x, &f.scope.filter)? {
            Extended::Never(support) => self.push(
                Fact::RowPredicate(RowPredicateFact {
                    scope,
                    predicate,
                    unknown: f.unknown,
                }),
                "join/row_predicate",
                std::iter::once(id.clone()).chain(support),
            ),
            Extended::OutOfScope => self.push(
                Fact::RowPredicate(RowPredicateFact {
                    scope,
                    predicate,
                    unknown: f.unknown,
                }),
                "join/row_predicate",
                [id.clone()],
            ),
            // `g IS NOT NULL => P`: null-extended rows are exactly those with `g IS NULL`.
            Extended::Guard(g) => self.push(
                Fact::RowPredicate(RowPredicateFact {
                    scope,
                    predicate: Predicate::any([Predicate::is_null(col(g)), predicate]),
                    unknown: f.unknown,
                }),
                "join/row_predicate_guarded",
                [id.clone()],
            ),
        }
        Ok(())
    }

    fn not_null(&mut self, x: Side, id: &FactId, f: &NotNullFact) -> Result<(), Miss> {
        let a = self.a;
        let map = &a.maps[x.index()];
        let scope = map.scope(&f.scope, &a.step.output)?;
        let aliases = map.aliases(&f.column)?;
        let mode = self.ext_mode(x, &f.scope.filter)?;
        let before = self.derived.len();
        for alias in aliases {
            match &mode {
                Extended::Never(support) => self.push(
                    Fact::NotNull(NotNullFact {
                        scope: scope.clone(),
                        column: alias,
                    }),
                    "join/not_null",
                    std::iter::once(id.clone()).chain(support.iter().cloned()),
                ),
                Extended::OutOfScope => self.push(
                    Fact::NotNull(NotNullFact {
                        scope: scope.clone(),
                        column: alias,
                    }),
                    "join/not_null",
                    [id.clone()],
                ),
                Extended::Guard(g) => {
                    if *g == alias {
                        continue;
                    }
                    self.push(
                        Fact::RowPredicate(RowPredicateFact {
                            scope: scope.clone(),
                            predicate: Predicate::any([
                                Predicate::is_null(col(g.clone())),
                                Predicate::is_not_null(col(alias)),
                            ]),
                            unknown: UnknownHandling::Violates,
                        }),
                        "join/not_null_guarded",
                        [id.clone()],
                    );
                }
            }
        }
        if self.derived.len() == before {
            return Err(miss(
                DropReason::Trivial,
                "the guarded statement is trivially true",
            ));
        }
        Ok(())
    }

    fn unique(&mut self, x: Side, id: &FactId, f: &UniqueFact) -> Result<(), Miss> {
        let a = self.a;
        let Some(amo) = a.side(x).at_most_once.clone() else {
            let why = a
                .avoids_fanout(x)
                .missing
                .map(|m| m.detail)
                .unwrap_or_default();
            return Err(miss(
                DropReason::JoinFanout,
                format!(
                    "a row of `{}` can match several rows, so a key of it repeats in the output; {why}",
                    a.relation(x)
                ),
            ));
        };
        let map = &a.maps[x.index()];
        let scope = map.scope(&f.scope, &a.step.output)?;
        let products = map.alias_product(&f.columns)?;
        let mut premises: Vec<FactId> = vec![id.clone()];
        premises.extend(amo);
        match a.never_extended(x) {
            Some(support) => {
                premises.extend(support.iter().cloned());
                for key in products {
                    self.push(
                        Fact::Unique(UniqueFact {
                            scope: scope.clone(),
                            columns: key,
                            matching: f.matching,
                        }),
                        "join/grain_preserved",
                        premises.clone(),
                    );
                }
            }
            None if excludes_null_row(&f.scope.filter) => {
                for key in products {
                    self.push(
                        Fact::Unique(UniqueFact {
                            scope: scope.clone(),
                            columns: key,
                            matching: f.matching,
                        }),
                        "join/grain_preserved",
                        premises.clone(),
                    );
                }
            }
            None => {
                // Null-extended rows carry NULL in every key column: under SQL matching they
                // conflict with nothing, under null-safe matching they all agree.
                for key in &products {
                    self.push(
                        Fact::Unique(UniqueFact {
                            scope: scope.clone(),
                            columns: key.clone(),
                            matching: Matching::Sql,
                        }),
                        "join/unique_null_extended",
                        premises.clone(),
                    );
                }
                if f.matching == Matching::NullSafe {
                    if let Some(g) = a.guard_column(x) {
                        let matched = Scope {
                            relation: scope.relation.clone(),
                            filter: Predicate::all([
                                scope.filter.clone(),
                                Predicate::is_not_null(col(g)),
                            ]),
                        };
                        for key in products {
                            self.push(
                                Fact::Unique(UniqueFact {
                                    scope: matched.clone(),
                                    columns: key,
                                    matching: Matching::NullSafe,
                                }),
                                "join/unique_matched_rows",
                                premises.clone(),
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn functional_dependency(
        &mut self,
        x: Side,
        id: &FactId,
        f: &FunctionalDependencyFact,
    ) -> Result<(), Miss> {
        let a = self.a;
        let map = &a.maps[x.index()];
        let mut scope = map.scope(&f.scope, &a.step.output)?;
        let determinants = map.alias_product(&f.determinant)?;
        let mut dependent: Vec<Column> = Vec::new();
        let mut first_miss = None;
        for d in &f.dependent {
            match map.aliases(d) {
                Ok(aliases) => {
                    for c in aliases {
                        if !dependent.contains(&c) {
                            dependent.push(c);
                        }
                    }
                }
                Err(m) => {
                    first_miss.get_or_insert(m);
                }
            }
        }
        if dependent.is_empty() {
            return Err(first_miss.unwrap_or_else(|| {
                miss(DropReason::HiddenColumn, "no dependent column survives")
            }));
        }
        let mut premises = vec![id.clone()];
        // Null-extended rows agree on everything (all NULL), including with a real row whose
        // determinant is NULL: restrict the dependency to matched rows.
        match self.ext_mode(x, &f.scope.filter)? {
            Extended::Never(support) => premises.extend(support),
            Extended::OutOfScope => {}
            Extended::Guard(g) => {
                scope.filter = Predicate::all([scope.filter, Predicate::is_not_null(col(g))]);
            }
        }
        for determinant in determinants {
            let fact = Fact::FunctionalDependency(FunctionalDependencyFact {
                scope: scope.clone(),
                determinant,
                dependent: dependent.clone(),
                determinant_matching: f.determinant_matching,
            });
            if fact.validate().is_err() {
                return Err(miss(
                    DropReason::Trivial,
                    "every surviving dependent column is part of the determinant",
                ));
            }
            self.push(fact, "join/functional_dependency", premises.clone());
        }
        Ok(())
    }

    fn inclusion(&mut self, x: Side, id: &FactId, f: &InclusionFact) -> Result<(), Miss> {
        let a = self.a;
        let rel = a.relation(x);
        let map = &a.maps[x.index()];
        let out_rel = &a.step.output;
        let child_here = f.child.relation == *rel;
        let parent_here = f.parent.relation == *rel;
        let mut premises = vec![id.clone()];
        let mut first_miss: Option<Miss> = None;

        // Child side: the output rows carry rows of this input (possibly fewer, possibly
        // repeated), so the tuples they contribute are among the input's tuples.
        let mut child: Option<(Scope, Vec<Vec<Column>>)> = None;
        if child_here {
            match (
                map.scope(&f.child, out_rel),
                map.alias_product(&f.child_columns),
            ) {
                (Ok(mut scope), Ok(cols)) => {
                    let mut ok = true;
                    // A null-extended row has an all-NULL tuple: exempt under SQL matching, a
                    // tuple needing its own parent under null-safe matching.
                    if f.matching == Matching::NullSafe {
                        match a.never_extended(x) {
                            Some(support) => premises.extend(support.iter().cloned()),
                            None if excludes_null_row(&f.child.filter) => {}
                            None => match a.guard_column(x) {
                                Some(g) => {
                                    scope.filter = Predicate::all([
                                        scope.filter,
                                        Predicate::is_not_null(col(g)),
                                    ]);
                                }
                                None => {
                                    ok = false;
                                    first_miss.get_or_insert(miss(
                                        DropReason::JoinNullExtension,
                                        "null-extended rows cannot be told apart from matched ones",
                                    ));
                                }
                            },
                        }
                    }
                    if ok {
                        child = Some((scope, cols));
                    }
                }
                (Err(m), _) | (_, Err(m)) => {
                    first_miss.get_or_insert(m);
                }
            }
        }

        // Parent side: only while every row of this input is kept.
        let mut parent: Option<(Scope, Vec<Vec<Column>>)> = None;
        if parent_here {
            match a.keeps_all_rows(x) {
                Some(support) => match (
                    map.scope(&f.parent, out_rel),
                    map.alias_product(&f.parent_columns),
                ) {
                    (Ok(scope), Ok(cols)) => {
                        premises.extend(support);
                        parent = Some((scope, cols));
                    }
                    (Err(m), _) | (_, Err(m)) => {
                        first_miss.get_or_insert(m);
                    }
                },
                None => {
                    first_miss.get_or_insert(miss(
                        DropReason::JoinMayDropRows,
                        format!(
                            "the join may drop rows of `{rel}`, which can remove the parent tuples the inclusion needs; {}",
                            a.preserves_rows(x)
                                .missing
                                .map(|m| m.detail)
                                .unwrap_or_default()
                        ),
                    ));
                }
            }
        }
        if child.is_none() && parent.is_none() {
            return Err(first_miss
                .unwrap_or_else(|| miss(DropReason::NotCarried, "the inclusion does not move")));
        }

        let mut multiplicity = f.multiplicity;
        if multiplicity == InclusionMultiplicity::Bag && child.is_some() {
            match &a.side(x).at_most_once {
                Some(support) => premises.extend(support.iter().cloned()),
                // A row that matches several rows is counted several times in the child.
                None => multiplicity = InclusionMultiplicity::Set,
            }
        }

        let child_variants: Vec<(Scope, Vec<Column>)> = match child {
            Some((s, cols)) => cols.into_iter().map(|c| (s.clone(), c)).collect(),
            None => vec![(f.child.clone(), f.child_columns.clone())],
        };
        let parent_variants: Vec<(Scope, Vec<Column>)> = match parent {
            Some((s, cols)) => cols.into_iter().map(|c| (s.clone(), c)).collect(),
            None => vec![(f.parent.clone(), f.parent_columns.clone())],
        };
        let n = child_variants.len().max(parent_variants.len());
        for i in 0..n {
            let (cs, cc) = child_variants[i.min(child_variants.len() - 1)].clone();
            let (ps, pc) = parent_variants[i.min(parent_variants.len() - 1)].clone();
            self.push(
                Fact::Inclusion(InclusionFact {
                    child: cs,
                    child_columns: cc,
                    parent: ps,
                    parent_columns: pc,
                    matching: f.matching,
                    multiplicity,
                }),
                "join/inclusion",
                premises.clone(),
            );
        }
        Ok(())
    }

    // ------------------------------------------------------------ what the step itself says

    /// Every kept row of an input is also an output row: a bag inclusion of the input into the
    /// output. For the preserved side of an outer join the join kind says so; elsewhere
    /// coverage does, scoped to the covered rows.
    ///
    /// Sound because each covered input row has at least one output row carrying its columns
    /// unchanged, and distinct input rows have distinct output rows, so no tuple is counted
    /// fewer times in the output than in the covered child.
    fn rows_preserved(&mut self) {
        let a = self.a;
        if matches!(a.step.kind, JoinKind::Anti) {
            return;
        }
        for x in [Side::Left, Side::Right] {
            let s = a.side(x);
            if !s.appears_in_output {
                continue;
            }
            let (filter, premises, rule) = if s.preserved_by_kind {
                (Predicate::True, Vec::new(), "join/rows_preserved")
            } else {
                match &s.matches.lower {
                    super::analysis::LowerBound::AtLeastOne { support } => {
                        (Predicate::True, support.clone(), "join/coverage")
                    }
                    super::analysis::LowerBound::Scoped {
                        filter, support, ..
                    } => (filter.clone(), support.clone(), "join/coverage_scoped"),
                    super::analysis::LowerBound::Zero { .. } => continue,
                }
            };
            let direct = a.direct_columns(x);
            if direct.is_empty() {
                continue;
            }
            let (child_columns, parent_columns): (Vec<Column>, Vec<Column>) =
                direct.into_iter().unzip();
            self.push(
                Fact::Inclusion(InclusionFact {
                    child: Scope::filtered(a.relation(x).clone(), filter),
                    child_columns,
                    parent: Scope::all(a.step.output.clone()),
                    parent_columns,
                    matching: Matching::NullSafe,
                    multiplicity: InclusionMultiplicity::Bag,
                }),
                rule,
                premises,
            );
        }
    }

    fn output_all(&self) -> Scope {
        Scope::all(self.a.step.output.clone())
    }

    fn matched(&mut self) {
        let a = self.a;
        let kind = a.step.kind;
        if matches!(kind, JoinKind::Anti | JoinKind::Cross) {
            return;
        }
        let mut support: Vec<FactId> = Vec::new();
        for x in [Side::Left, Side::Right] {
            if let Some(s) = a.never_extended(x) {
                support.extend(s.iter().cloned());
            }
        }
        // Visible aliases of the equated columns.
        let pairs: Vec<(Column, Column, Option<Column>, Option<Column>)> = a
            .step
            .equi_keys
            .iter()
            .map(|(l, r)| {
                let l_out = a.maps[0].aliases(l).ok().and_then(|v| v.into_iter().next());
                let r_out = a
                    .side(Side::Right)
                    .appears_in_output
                    .then(|| a.maps[1].aliases(r).ok().and_then(|v| v.into_iter().next()));
                (l.clone(), r.clone(), l_out, r_out.flatten())
            })
            .collect();

        if a.matched_only {
            for (_, _, l_out, r_out) in &pairs {
                for c in l_out.iter().chain(r_out.iter()) {
                    self.push(
                        Fact::NotNull(NotNullFact {
                            scope: self.output_all(),
                            column: c.clone(),
                        }),
                        "join/equi_key_not_null",
                        support.clone(),
                    );
                }
                if let (Some(l), Some(r)) = (l_out, r_out) {
                    self.push(
                        Fact::RowPredicate(RowPredicateFact {
                            scope: self.output_all(),
                            predicate: Predicate::eq(col(l.clone()), col(r.clone())),
                            unknown: UnknownHandling::Violates,
                        }),
                        "join/equi_key_equal",
                        support.clone(),
                    );
                }
            }
            // Every output row is a matched pair, so every output key tuple of one input occurs
            // among the key tuples of the rows of the other input that the condition admits.
            for (x, y) in [(Side::Left, Side::Right), (Side::Right, Side::Left)] {
                if !a.side(x).appears_in_output || !a.side(y).appears_in_output {
                    // A semi join: the right input is not output, but the inclusion into it is
                    // still true of the left rows.
                    if !(x == Side::Left && matches!(kind, JoinKind::Semi)) {
                        continue;
                    }
                }
                let outs: Vec<Option<Column>> = pairs
                    .iter()
                    .map(|(_, _, l, r)| {
                        if x == Side::Left {
                            l.clone()
                        } else {
                            r.clone()
                        }
                    })
                    .collect();
                if outs.is_empty() || outs.iter().any(Option::is_none) {
                    continue;
                }
                let child_columns: Vec<Column> = outs.into_iter().flatten().collect();
                let parent_columns: Vec<Column> = a.pairs(x).into_iter().map(|(_, y)| y).collect();
                self.push(
                    Fact::Inclusion(InclusionFact {
                        child: self.output_all(),
                        child_columns,
                        parent: Scope::filtered(a.relation(y).clone(), a.own_condition(y).clone()),
                        parent_columns,
                        matching: Matching::Sql,
                        multiplicity: InclusionMultiplicity::Set,
                    }),
                    "join/matched_inclusion",
                    support.clone(),
                );
            }
            // The `ON` conjuncts over one input hold for every output row.
            for x in [Side::Left, Side::Right] {
                if !a.side(x).appears_in_output {
                    continue;
                }
                if let Some(p) = self.mapped_condition(x) {
                    self.push(
                        Fact::RowPredicate(RowPredicateFact {
                            scope: self.output_all(),
                            predicate: p,
                            unknown: UnknownHandling::Violates,
                        }),
                        "join/on_condition",
                        support.clone(),
                    );
                }
            }
            return;
        }

        // Some output rows are null-extended: state what holds of every row, guarded.
        if !matches!(kind, JoinKind::Left | JoinKind::Right | JoinKind::Full) {
            return;
        }
        let l_ext = a.never_extended(Side::Left).is_none();
        let r_ext = a.never_extended(Side::Right).is_none();
        for (_, _, l_out, r_out) in &pairs {
            if let (Some(l), Some(r)) = (l_out, r_out) {
                let mut alternatives = Vec::new();
                if l_ext {
                    alternatives.push(Predicate::is_null(col(l.clone())));
                }
                if r_ext {
                    alternatives.push(Predicate::is_null(col(r.clone())));
                }
                alternatives.push(Predicate::eq(col(l.clone()), col(r.clone())));
                self.push(
                    Fact::RowPredicate(RowPredicateFact {
                        scope: self.output_all(),
                        predicate: Predicate::any(alternatives),
                        unknown: UnknownHandling::Violates,
                    }),
                    "join/equi_key_equal_guarded",
                    support.clone(),
                );
            }
        }
        // A row is matched exactly when no side that can be null-extended is null-extended in
        // it, so an `ON` conjunct over either input holds unless one of those guards is NULL.
        let mut guards: Vec<Predicate> = Vec::new();
        let mut all_guarded = true;
        for (s, extended) in [(Side::Left, l_ext), (Side::Right, r_ext)] {
            if !extended {
                continue;
            }
            match a.guard_column(s) {
                Some(g) => guards.push(Predicate::is_null(col(g))),
                None => all_guarded = false,
            }
        }
        if all_guarded && !guards.is_empty() {
            for x in [Side::Left, Side::Right] {
                let Some(p) = self.mapped_condition(x) else {
                    continue;
                };
                let mut alternatives = guards.clone();
                alternatives.push(p);
                self.push(
                    Fact::RowPredicate(RowPredicateFact {
                        scope: self.output_all(),
                        predicate: Predicate::any(alternatives),
                        unknown: UnknownHandling::Violates,
                    }),
                    "join/on_condition_guarded",
                    support.clone(),
                );
            }
        }
    }

    /// The `ON` conjuncts over `x` that survive renaming into the output, as one predicate.
    fn mapped_condition(&self, x: Side) -> Option<Predicate> {
        let map = &self.a.maps[x.index()];
        let kept: Vec<Predicate> = conjuncts(self.a.own_condition(x))
            .iter()
            .filter_map(|c| map.predicate(c).ok())
            .collect();
        (!kept.is_empty()).then(|| conjunction(kept))
    }

    /// A key of each input together is a key of the output: an output row is determined by the
    /// pair of input rows it comes from, and each pair occurs at most once.
    ///
    /// The conclusion is null-safe only when no mixture of null-extended rows can agree: both
    /// premises null-safe and no `FULL` join (a left-only and a right-only row both look like
    /// all-`NULL` on the other side's key).
    fn pair_keys(&mut self) {
        let a = self.a;
        if matches!(a.step.kind, JoinKind::Semi | JoinKind::Anti) {
            return;
        }
        let uniques = |x: Side| -> Vec<(FactId, UniqueFact)> {
            let mut v: Vec<(FactId, UniqueFact)> = a
                .facts
                .iter()
                .filter_map(|f| match &f.fact {
                    Fact::Unique(u) if u.scope.relation == *a.relation(x) => {
                        Some((f.id.clone(), u.clone()))
                    }
                    _ => None,
                })
                .collect();
            v.sort_by(|p, q| (p.1.columns.len(), &p.0).cmp(&(q.1.columns.len(), &q.0)));
            v.truncate(4);
            v
        };
        let (left, right) = (uniques(Side::Left), uniques(Side::Right));
        let null_safe_ok = matches!(
            a.step.kind,
            JoinKind::Inner | JoinKind::Left | JoinKind::Right | JoinKind::Cross
        );
        for (lid, lu) in &left {
            for (rid, ru) in &right {
                let out = &a.step.output;
                let (Ok(ls), Ok(rs)) = (
                    a.maps[0].scope(&lu.scope, out),
                    a.maps[1].scope(&ru.scope, out),
                ) else {
                    continue;
                };
                let (Ok(mut lk), Ok(mut rk)) = (
                    a.maps[0].alias_product(&lu.columns),
                    a.maps[1].alias_product(&ru.columns),
                ) else {
                    continue;
                };
                if lk.is_empty() || rk.is_empty() {
                    continue;
                }
                let mut columns = lk.remove(0);
                columns.extend(rk.remove(0));
                let matching = if null_safe_ok
                    && lu.matching == Matching::NullSafe
                    && ru.matching == Matching::NullSafe
                {
                    Matching::NullSafe
                } else {
                    Matching::Sql
                };
                self.push(
                    Fact::Unique(UniqueFact {
                        scope: Scope {
                            relation: out.clone(),
                            filter: Predicate::all([ls.filter, rs.filter]),
                        },
                        columns,
                        matching,
                    }),
                    "join/pair_key_unique",
                    [lid.clone(), rid.clone()],
                );
            }
        }
        let _ = join_columns;
    }
}
