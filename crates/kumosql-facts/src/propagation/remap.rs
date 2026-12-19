//! Renaming facts through a column map, and the carry rules shared by projections, filters and
//! groupings.
//!
//! The three single-input steps differ in what the *map* contains and in how rows change, not in
//! how a fact's columns are rewritten:
//!
//! * projection: every selected column; rows are 1:1;
//! * filter: every column; rows are a sub-bag;
//! * grouping: only the grouping keys that are selected; one row per distinct key tuple, so a
//!   fact survives exactly when everything it reads is a key (the group is then wholly in or out
//!   of any scope, and equal-key rows were collapsed, which only helps uniqueness-like facts).

use std::collections::{BTreeMap, BTreeSet};

use crate::fact::{
    DisjointKeysFact, Fact, FunctionalDependencyFact, InclusionFact, InclusionMultiplicity,
    Matching, NotNullFact, RowPredicateFact, Scope, UniqueFact,
};
use crate::ident::{Column, FactId, Relation};
use crate::predicate::{Predicate, Term};
use crate::propagation::rule::{DropReason, Outcome};
use crate::propagation::step::{ColumnBinding, ColumnSource, TransferGuarantee, ValueTransform};

/// A fact needs a column the map does not have.
#[derive(Clone, Debug)]
pub(crate) struct Miss {
    pub reason: DropReason,
    pub detail: String,
}

/// How many alias combinations a multi-column fact fans out to at most.
const MAX_ALIAS_COMBINATIONS: usize = 8;

/// What a fact needs from a column it reads through a [`ValueTransform`].
#[derive(Clone, Copy, Debug)]
pub(crate) enum Need {
    /// The column is part of a key or determinant compared with this matching.
    Key(Matching),
    /// The column is a dependent of a functional dependency.
    Dependent,
    /// The column is non-null.
    NotNull,
}

impl Need {
    /// The first guarantee `t` lacks for this need, if any.
    fn missing(self, t: &ValueTransform) -> Option<(&'static str, &TransferGuarantee)> {
        fn check<'g>(
            name: &'static str,
            g: &'g TransferGuarantee,
        ) -> Option<(&'static str, &'g TransferGuarantee)> {
            (!g.is_established()).then_some((name, g))
        }
        match self {
            Need::Key(Matching::NullSafe) => check("reflect identity", &t.reflects),
            Need::Key(Matching::Sql) => check("reflect identity", &t.reflects).or_else(|| {
                check(
                    "keep NULL exactly where the input is NULL",
                    &t.null_faithful,
                )
            }),
            Need::Dependent => check("preserve identity", &t.preserves),
            Need::NotNull => check(
                "keep NULL exactly where the input is NULL",
                &t.null_faithful,
            ),
        }
    }
}

/// Input column -> output columns that carry its value unchanged.
#[derive(Clone, Debug)]
pub(crate) struct ColumnMap {
    identity: bool,
    map: BTreeMap<Column, Vec<Column>>,
    /// Input column -> outputs that are a proved function of it.
    transformed: BTreeMap<Column, Vec<(Column, ValueTransform)>>,
    /// Input column -> (output column, reason) for opaque outputs that read it.
    opaque_readers: BTreeMap<Column, (Column, String)>,
    hidden_detail: &'static str,
}

impl ColumnMap {
    /// Every column maps to itself.
    pub fn identity() -> Self {
        Self {
            identity: true,
            map: BTreeMap::new(),
            transformed: BTreeMap::new(),
            opaque_readers: BTreeMap::new(),
            hidden_detail: "is not available",
        }
    }

    /// From a projection's bindings.
    pub fn from_bindings(bindings: &[ColumnBinding]) -> Self {
        let mut me = Self {
            identity: false,
            map: BTreeMap::new(),
            transformed: BTreeMap::new(),
            opaque_readers: BTreeMap::new(),
            hidden_detail: "is not selected unchanged",
        };
        for b in bindings {
            match &b.source {
                ColumnSource::Column { name } => {
                    let aliases = me.map.entry(name.clone()).or_default();
                    if !aliases.contains(&b.output) {
                        aliases.push(b.output.clone());
                    }
                }
                ColumnSource::Transformed { name, transform } => {
                    let outputs = me.transformed.entry(name.clone()).or_default();
                    if !outputs.iter().any(|(o, _)| *o == b.output) {
                        outputs.push((b.output.clone(), transform.clone()));
                    }
                }
                ColumnSource::Opaque { reason, reads } => {
                    for r in reads {
                        me.opaque_readers
                            .entry(r.clone())
                            .or_insert_with(|| (b.output.clone(), reason.clone()));
                    }
                }
            }
        }
        me
    }

    /// The output columns that carry `column` for a fact that needs `need`: its unchanged aliases
    /// first, then the transformed outputs whose guarantees suffice. The flag marks an output
    /// reached through a transformation.
    pub fn aliases_for(&self, column: &Column, need: Need) -> Result<Vec<(Column, bool)>, Miss> {
        let mut out: Vec<(Column, bool)> = match self.aliases(column) {
            Ok(direct) => direct.into_iter().map(|c| (c, false)).collect(),
            Err(_) => Vec::new(),
        };
        let mut refusal = None;
        for (output, t) in self.transformed.get(column).into_iter().flatten() {
            match need.missing(t) {
                None => out.push((output.clone(), true)),
                Some((what, g)) => {
                    refusal.get_or_insert_with(|| Miss {
                        reason: DropReason::TransformedValue,
                        detail: format!(
                            "column `{column}` only feeds output `{output}` through {}, which is not proved to {what} ({})",
                            t.function,
                            g.reason()
                        ),
                    });
                }
            }
        }
        if out.is_empty() {
            return Err(refusal.unwrap_or_else(|| self.miss(column)));
        }
        Ok(out)
    }

    /// Every combination of [`aliases_for`](Self::aliases_for) of `columns`, capped. The flag
    /// marks a combination that uses a transformed output. The first combination uses first
    /// aliases.
    pub fn alias_product_for(
        &self,
        columns: &[Column],
        need: Need,
    ) -> Result<Vec<(Vec<Column>, bool)>, Miss> {
        let mut product: Vec<(Vec<Column>, bool)> = vec![(Vec::new(), false)];
        for c in columns {
            let aliases = self.aliases_for(c, need)?;
            let mut next = Vec::new();
            'outer: for (prefix, via) in &product {
                for (a, t) in &aliases {
                    let mut p = prefix.clone();
                    p.push(a.clone());
                    next.push((p, *via || *t));
                    if next.len() >= MAX_ALIAS_COMBINATIONS {
                        break 'outer;
                    }
                }
            }
            product = next;
        }
        Ok(product)
    }

    /// From explicit (input, output) pairs; grouping uses only its selected keys.
    pub fn from_pairs(
        pairs: impl IntoIterator<Item = (Column, Column)>,
        hidden_detail: &'static str,
    ) -> Self {
        let mut map: BTreeMap<Column, Vec<Column>> = BTreeMap::new();
        for (from, to) in pairs {
            let aliases = map.entry(from).or_default();
            if !aliases.contains(&to) {
                aliases.push(to);
            }
        }
        Self {
            identity: false,
            map,
            transformed: BTreeMap::new(),
            opaque_readers: BTreeMap::new(),
            hidden_detail,
        }
    }

    pub fn aliases(&self, column: &Column) -> Result<Vec<Column>, Miss> {
        if self.identity {
            return Ok(vec![column.clone()]);
        }
        match self.map.get(column) {
            Some(a) if !a.is_empty() => Ok(a.clone()),
            _ => Err(self.miss(column)),
        }
    }

    pub fn first(&self, column: &Column) -> Result<Column, Miss> {
        Ok(self.aliases(column)?.remove(0))
    }

    fn miss(&self, column: &Column) -> Miss {
        if let Some((output, t)) = self.transformed.get(column).and_then(|v| v.first()) {
            Miss {
                reason: DropReason::TransformedValue,
                detail: format!(
                    "column `{column}` only feeds output `{output}` through {}; row conditions, scopes and inclusions compare values, which a transformation changes",
                    t.function
                ),
            }
        } else if let Some((output, reason)) = self.opaque_readers.get(column) {
            Miss {
                reason: DropReason::OpaqueExpression,
                detail: format!(
                    "column `{column}` only feeds output `{output}`, an expression the rules do not model ({reason})"
                ),
            }
        } else {
            Miss {
                reason: DropReason::HiddenColumn,
                detail: format!("column `{column}` {}", self.hidden_detail),
            }
        }
    }

    /// Every combination of aliases for `columns`, capped. The first combination uses first
    /// aliases.
    pub fn alias_product(&self, columns: &[Column]) -> Result<Vec<Vec<Column>>, Miss> {
        let mut product: Vec<Vec<Column>> = vec![Vec::new()];
        for c in columns {
            let aliases = self.aliases(c)?;
            let mut next = Vec::new();
            'outer: for prefix in &product {
                for a in &aliases {
                    let mut p = prefix.clone();
                    p.push(a.clone());
                    next.push(p);
                    if next.len() >= MAX_ALIAS_COMBINATIONS {
                        break 'outer;
                    }
                }
            }
            product = next;
        }
        Ok(product)
    }

    pub fn predicate(&self, p: &Predicate) -> Result<Predicate, Miss> {
        Ok(match p {
            Predicate::True | Predicate::False => p.clone(),
            Predicate::Compare { cmp, left, right } => Predicate::Compare {
                cmp: *cmp,
                left: self.term(left)?,
                right: self.term(right)?,
            },
            Predicate::IsNull { term } => Predicate::IsNull {
                term: self.term(term)?,
            },
            Predicate::In { term, values } => Predicate::In {
                term: self.term(term)?,
                values: values.clone(),
            },
            Predicate::Not { operand } => Predicate::Not {
                operand: Box::new(self.predicate(operand)?),
            },
            Predicate::And { operands } => Predicate::And {
                operands: operands
                    .iter()
                    .map(|o| self.predicate(o))
                    .collect::<Result<_, _>>()?,
            },
            Predicate::Or { operands } => Predicate::Or {
                operands: operands
                    .iter()
                    .map(|o| self.predicate(o))
                    .collect::<Result<_, _>>()?,
            },
        })
    }

    fn term(&self, t: &Term) -> Result<Term, Miss> {
        match t {
            Term::Column { name } => Ok(Term::Column {
                name: self.first(name)?,
            }),
            Term::Value { .. } => Ok(t.clone()),
            Term::Arith { op, left, right } => Ok(Term::Arith {
                op: *op,
                left: Box::new(self.term(left)?),
                right: Box::new(self.term(right)?),
            }),
        }
    }

    pub fn scope(&self, scope: &Scope, output: &Relation) -> Result<Scope, Miss> {
        let filter = self.predicate(&scope.filter).map_err(|m| Miss {
            reason: DropReason::ScopeNotCarried,
            detail: format!("the scope filter reads a column that is gone: {}", m.detail),
        })?;
        Ok(Scope {
            relation: output.clone(),
            filter,
        })
    }
}

/// The top-level conjuncts of a predicate, normalized. `TRUE` has none.
pub(crate) fn conjuncts(p: &Predicate) -> Vec<Predicate> {
    match p.normalized() {
        Predicate::True => Vec::new(),
        Predicate::And { operands } => operands,
        other => vec![other],
    }
}

/// A predicate from conjuncts (`TRUE` for none).
pub(crate) fn conjunction(mut parts: Vec<Predicate>) -> Predicate {
    match parts.len() {
        0 => Predicate::True,
        1 => parts.remove(0),
        _ => Predicate::And { operands: parts },
    }
}

/// How a step changes the rows, as far as carrying inclusions is concerned.
#[derive(Clone, Copy, Debug)]
pub(crate) enum RowEffect<'a> {
    /// One output row per input row (a projection).
    OneToOne,
    /// A sub-bag of the input rows. `exact` is the filter when it is exactly the step's
    /// condition.
    SubBag { exact: Option<&'a Predicate> },
    /// One row per distinct key tuple.
    Grouped,
}

pub(crate) struct Carry<'a> {
    pub input: &'a Relation,
    pub output: &'a Relation,
    pub map: &'a ColumnMap,
    pub effect: RowEffect<'a>,
    pub rule: &'a str,
}

impl Carry<'_> {
    /// Carries `fact` (about `self.input`) across the step, or reports why it stops.
    pub fn carry(&self, id: &FactId, fact: &Fact, out: &mut Outcome) {
        let result = match fact {
            Fact::RowPredicate(f) if f.scope.relation == *self.input => {
                self.row_predicate(id, f, out)
            }
            Fact::Unique(f) if f.scope.relation == *self.input => self.unique(id, f, out),
            Fact::NotNull(f) if f.scope.relation == *self.input => self.not_null(id, f, out),
            Fact::FunctionalDependency(f) if f.scope.relation == *self.input => self.fd(id, f, out),
            Fact::Inclusion(f)
                if f.child.relation == *self.input || f.parent.relation == *self.input =>
            {
                self.inclusion(id, f, out)
            }
            Fact::DisjointKeys(f)
                if f.left.relation == *self.input || f.right.relation == *self.input =>
            {
                self.disjoint(id, f, out)
            }
            Fact::ColumnAgreement(_) => Err(Miss {
                reason: DropReason::NotCarriedByStep,
                detail: "column agreement is not propagated across single-relation steps"
                    .to_owned(),
            }),
            Fact::Custom(_) => Err(Miss {
                reason: DropReason::UnknownFactKind,
                detail: "custom facts have no propagation semantics".to_owned(),
            }),
            _ => Err(Miss {
                reason: DropReason::UnknownFactKind,
                detail: format!(
                    "fact kind `{}` is not handled by this rule",
                    fact.kind_name()
                ),
            }),
        };
        if let Err(miss) = result {
            out.drop_fact(id.clone(), miss.reason, miss.detail);
        }
    }

    fn rule(&self, what: &str) -> String {
        format!("{}/{what}", self.rule)
    }

    fn row_predicate(
        &self,
        id: &FactId,
        f: &RowPredicateFact,
        out: &mut Outcome,
    ) -> Result<(), Miss> {
        let scope = self.map.scope(&f.scope, self.output)?;
        // Keep the conjuncts whose columns survive. For TRUE-required predicates a conjunct is
        // implied by the whole; for not-FALSE predicates likewise (a FALSE conjunct makes the
        // conjunction FALSE).
        let mut kept = Vec::new();
        let mut first_miss = None;
        for c in conjuncts(&f.predicate) {
            match self.map.predicate(&c) {
                Ok(m) => kept.push(m),
                Err(miss) => {
                    first_miss.get_or_insert(miss);
                }
            }
        }
        if kept.is_empty() {
            return Err(first_miss.unwrap_or(Miss {
                reason: DropReason::Trivial,
                detail: "the condition is TRUE".to_owned(),
            }));
        }
        out.derive(
            Fact::RowPredicate(RowPredicateFact {
                scope,
                predicate: conjunction(kept),
                unknown: f.unknown,
            }),
            self.rule("row_predicate"),
            [id.clone()],
        );
        Ok(())
    }

    /// The rule name, marked when the conclusion crossed a transformed column.
    fn rule_via(&self, what: &str, transformed: bool) -> String {
        if transformed {
            self.rule(&format!("{what}_transformed"))
        } else {
            self.rule(what)
        }
    }

    /// Sound through a transformed key column: two output rows that agree on the key agree on
    /// the transformed value, so (`reflects`) they agree null-safely on the input value. For
    /// `Sql` matching the agreeing values are non-NULL, so (`null_faithful`) the inputs are too.
    /// Agreement on the input key contradicts the premise.
    fn unique(&self, id: &FactId, f: &UniqueFact, out: &mut Outcome) -> Result<(), Miss> {
        let scope = self.map.scope(&f.scope, self.output)?;
        for (columns, via) in self
            .map
            .alias_product_for(&f.columns, Need::Key(f.matching))?
        {
            out.derive(
                Fact::Unique(UniqueFact {
                    scope: scope.clone(),
                    columns,
                    matching: f.matching,
                }),
                self.rule_via("unique", via),
                [id.clone()],
            );
        }
        Ok(())
    }

    fn not_null(&self, id: &FactId, f: &NotNullFact, out: &mut Outcome) -> Result<(), Miss> {
        let scope = self.map.scope(&f.scope, self.output)?;
        for (column, via) in self.map.aliases_for(&f.column, Need::NotNull)? {
            out.derive(
                Fact::NotNull(NotNullFact {
                    scope: scope.clone(),
                    column,
                }),
                self.rule_via("not_null", via),
                [id.clone()],
            );
        }
        Ok(())
    }

    fn fd(&self, id: &FactId, f: &FunctionalDependencyFact, out: &mut Outcome) -> Result<(), Miss> {
        let scope = self.map.scope(&f.scope, self.output)?;
        // A hidden determinant column ends the dependency: no subset of it determines anything.
        // A transformed determinant needs the same guarantees as a key column.
        let determinants = self
            .map
            .alias_product_for(&f.determinant, Need::Key(f.determinant_matching))?;
        // Dependents that survive stay; a dependency onto fewer columns is weaker and true. A
        // transformed dependent needs only that equal inputs give equal outputs.
        let mut dependent: Vec<Column> = Vec::new();
        let mut dependent_via = false;
        let mut first_miss = None;
        for d in &f.dependent {
            match self.map.aliases_for(d, Need::Dependent) {
                Ok(aliases) => {
                    for (a, via) in aliases {
                        if !dependent.contains(&a) {
                            dependent_via |= via;
                            dependent.push(a);
                        }
                    }
                }
                Err(miss) => {
                    first_miss.get_or_insert(miss);
                }
            }
        }
        if dependent.is_empty() {
            return Err(first_miss.unwrap_or(Miss {
                reason: DropReason::HiddenColumn,
                detail: "no dependent column survives".to_owned(),
            }));
        }
        for (determinant, via) in determinants {
            let rule = self.rule_via("functional_dependency", via || dependent_via);
            let fact = Fact::FunctionalDependency(FunctionalDependencyFact {
                scope: scope.clone(),
                determinant,
                dependent: dependent.clone(),
                determinant_matching: f.determinant_matching,
            });
            if fact.validate().is_err() {
                return Err(Miss {
                    reason: DropReason::Trivial,
                    detail: "every surviving dependent column is part of the determinant"
                        .to_owned(),
                });
            }
            out.derive(fact, rule, [id.clone()]);
        }
        Ok(())
    }

    fn inclusion(&self, id: &FactId, f: &InclusionFact, out: &mut Outcome) -> Result<(), Miss> {
        let child_here = f.child.relation == *self.input;
        let parent_here = f.parent.relation == *self.input;

        // Child side: rows of the output are rows of the input (possibly fewer), so the tuples
        // they contribute are among the input's tuples, which the parent already covers.
        let child = if child_here {
            Some((
                self.map.scope(&f.child, self.output)?,
                self.map.alias_product(&f.child_columns)?,
            ))
        } else {
            None
        };

        // Parent side: depends on what the step does to the rows.
        let parent = if parent_here {
            match self.parent_side(f) {
                Ok(side) => Some(side),
                // A self-inclusion: the child side may still move to the output while the
                // parent stays on the input relation, which is still true.
                Err(_) if child_here => None,
                Err(miss) => return Err(miss),
            }
        } else {
            None
        };

        let multiplicity = match (&self.effect, parent_here && parent.is_some()) {
            // Fewer or different parent rows can undercount tuples: only set inclusion remains.
            (RowEffect::SubBag { .. } | RowEffect::Grouped, true) => InclusionMultiplicity::Set,
            _ => f.multiplicity,
        };

        let child_variants: Vec<(Scope, Vec<Column>)> = match child {
            Some((scope, products)) => products.into_iter().map(|p| (scope.clone(), p)).collect(),
            None => vec![(f.child.clone(), f.child_columns.clone())],
        };
        let parent_variants: Vec<(Scope, Vec<Column>)> = match parent {
            Some((scope, products)) => products.into_iter().map(|p| (scope.clone(), p)).collect(),
            None => vec![(f.parent.clone(), f.parent_columns.clone())],
        };
        // Pair variants positionally to keep the fan-out linear.
        let n = child_variants.len().max(parent_variants.len());
        for i in 0..n {
            let (cs, cc) = child_variants[i.min(child_variants.len() - 1)].clone();
            let (ps, pc) = parent_variants[i.min(parent_variants.len() - 1)].clone();
            out.derive(
                Fact::Inclusion(InclusionFact {
                    child: cs,
                    child_columns: cc,
                    parent: ps,
                    parent_columns: pc,
                    matching: f.matching,
                    multiplicity,
                }),
                self.rule("inclusion"),
                [id.clone()],
            );
        }
        Ok(())
    }

    /// Every step this carrier models keeps, for the columns it maps, only key tuples the input
    /// already had (a projection, a sub-bag, or one row per group). Fewer tuples on a side
    /// cannot create a shared key, so each side on the input moves to the output.
    fn disjoint(&self, id: &FactId, f: &DisjointKeysFact, out: &mut Outcome) -> Result<(), Miss> {
        let side = |scope: &Scope, columns: &[Column]| -> Result<Vec<(Scope, Vec<Column>)>, Miss> {
            if scope.relation == *self.input {
                let moved = self.map.scope(scope, self.output)?;
                Ok(self
                    .map
                    .alias_product(columns)?
                    .into_iter()
                    .map(|c| (moved.clone(), c))
                    .collect())
            } else {
                Ok(vec![(scope.clone(), columns.to_vec())])
            }
        };
        let left = side(&f.left, &f.left_columns)?;
        let right = side(&f.right, &f.right_columns)?;
        // Pair variants positionally to keep the fan-out linear.
        for i in 0..left.len().max(right.len()) {
            let (ls, lc) = left[i.min(left.len() - 1)].clone();
            let (rs, rc) = right[i.min(right.len() - 1)].clone();
            out.derive(
                Fact::DisjointKeys(DisjointKeysFact {
                    left: ls,
                    left_columns: lc,
                    right: rs,
                    right_columns: rc,
                    matching: f.matching,
                }),
                self.rule("disjoint_keys"),
                [id.clone()],
            );
        }
        Ok(())
    }

    /// The parent scope and columns after the step, or why the inclusion cannot reach it.
    fn parent_side(&self, f: &InclusionFact) -> Result<(Scope, Vec<Vec<Column>>), Miss> {
        match self.effect {
            RowEffect::OneToOne | RowEffect::Grouped => Ok((
                self.map.scope(&f.parent, self.output)?,
                self.map.alias_product(&f.parent_columns)?,
            )),
            RowEffect::SubBag { exact } => {
                if let Some(p) = exact {
                    if !p.is_always() && !child_guarantees_filter(f, p) {
                        return Err(destroyed());
                    }
                } else {
                    return Err(destroyed());
                }
                Ok((
                    self.map.scope(&f.parent, self.output)?,
                    self.map.alias_product(&f.parent_columns)?,
                ))
            }
        }
    }
}

fn destroyed() -> Miss {
    Miss {
        reason: DropReason::ParentFilterMayDestroyInclusion,
        detail: "the step filters the parent side and the child does not guarantee the filter on the key columns"
            .to_owned(),
    }
}

/// True when every row the child contributes already satisfies the parent filter `p`, so
/// filtering the parent by `p` cannot remove a match.
///
/// Sound because: `p` reads only parent key columns, a matching parent row has the child's key
/// values in those columns, so `p` on the parent row equals `p` with the key columns replaced by
/// the child's, and every in-scope child row makes each such conjunct `TRUE` because it is one
/// of the child scope's own conjuncts. (Child tuples that are exempt under `Matching::Sql`
/// because they contain `NULL` need no parent at all.)
fn child_guarantees_filter(f: &InclusionFact, p: &Predicate) -> bool {
    let pairs: BTreeMap<&Column, &Column> = f
        .parent_columns
        .iter()
        .zip(f.child_columns.iter())
        .collect();
    // A parent column paired with two different child columns is not a function.
    let mut seen: BTreeMap<&Column, &Column> = BTreeMap::new();
    for (p_col, c_col) in f.parent_columns.iter().zip(f.child_columns.iter()) {
        if let Some(prev) = seen.insert(p_col, c_col) {
            if prev != c_col {
                return false;
            }
        }
    }
    let child_conjuncts: BTreeSet<Predicate> = conjuncts(&f.child.filter).into_iter().collect();
    let parts = conjuncts(p);
    parts.iter().all(|c| {
        if !c.columns().iter().all(|col| pairs.contains_key(col)) {
            return false;
        }
        let renamed = ColumnMap::from_pairs(
            pairs
                .iter()
                .map(|(parent, child)| ((*parent).clone(), (*child).clone())),
            "is not a key column",
        );
        match renamed.predicate(c) {
            Ok(r) => child_conjuncts.contains(&r.normalized()),
            Err(_) => false,
        }
    })
}
