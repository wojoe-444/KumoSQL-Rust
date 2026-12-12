//! Rules for steps with one input: projection, filter, grouping; and the boundary rules
//! (opaque steps and the join placeholder).

use crate::fact::{Fact, FunctionalDependencyFact, Matching, NotNullFact, RowPredicateFact};
use crate::fact::{Scope, UniqueFact, UnknownHandling};
use crate::ident::Column;
use crate::propagation::nullability::{constant_columns, non_null_when_true};
use crate::propagation::remap::{conjunction, conjuncts, Carry, ColumnMap, RowEffect};
use crate::propagation::rule::{DropReason, InputFact, Outcome, PropagationRule};
use crate::propagation::step::{OpaqueKind, Step};

/// `SELECT` of columns: facts whose columns survive unchanged flow through under their new names.
///
/// Rule names: `project/unique`, `project/not_null`, `project/row_predicate`,
/// `project/functional_dependency`, `project/inclusion`.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProjectRule;

impl PropagationRule for ProjectRule {
    fn name(&self) -> &'static str {
        "project"
    }

    fn handles(&self, step: &Step) -> bool {
        matches!(step, Step::Project(_))
    }

    fn propagate(&self, step: &Step, inputs: &[InputFact], out: &mut Outcome) {
        let Step::Project(s) = step else { return };
        let map = ColumnMap::from_bindings(&s.columns);
        let carry = Carry {
            input: &s.input,
            output: &s.output,
            map: &map,
            effect: RowEffect::OneToOne,
            rule: "project",
        };
        for f in inputs {
            carry.carry(&f.id, &f.fact, out);
        }
    }
}

/// `WHERE`, `HAVING`, `QUALIFY`, `LIMIT`, `DISTINCT`: a sub-bag of the input rows.
///
/// Carries what a sub-bag keeps (uniqueness, non-nullness, dependencies, row conditions,
/// inclusions **from** the filtered relation), refuses what a filter can break (inclusions
/// **into** it, unless the child guarantees the condition), and strengthens: the condition
/// becomes a row predicate, a predicate that rejects `NULL` makes columns non-null, and an
/// equality with a literal makes the column constant.
///
/// Rule names: `filter/where`, `filter/where_not_null`, `filter/constant_column`,
/// `filter/distinct` for what the step itself guarantees, and `filter/<kind>` for carried facts.
#[derive(Clone, Copy, Debug, Default)]
pub struct FilterRule;

impl PropagationRule for FilterRule {
    fn name(&self) -> &'static str {
        "filter"
    }

    fn handles(&self, step: &Step) -> bool {
        matches!(step, Step::Filter(_))
    }

    fn propagate(&self, step: &Step, inputs: &[InputFact], out: &mut Outcome) {
        let Step::Filter(s) = step else { return };
        let map = ColumnMap::identity();
        let exact = (s.complete && s.deduplicate.is_none()).then_some(&s.predicate);
        let carry = Carry {
            input: &s.input,
            output: &s.output,
            map: &map,
            effect: RowEffect::SubBag { exact },
            rule: "filter",
        };
        for f in inputs {
            carry.carry(&f.id, &f.fact, out);
        }

        let all_rows = Scope::all(s.output.clone());
        let parts = conjuncts(&s.predicate);
        if !parts.is_empty() {
            out.derive(
                Fact::RowPredicate(RowPredicateFact {
                    scope: all_rows.clone(),
                    predicate: conjunction(parts.clone()),
                    unknown: UnknownHandling::Violates,
                }),
                "filter/where",
                [],
            );
        }
        for column in non_null_when_true(&s.predicate) {
            out.derive(
                Fact::NotNull(NotNullFact {
                    scope: all_rows.clone(),
                    column,
                }),
                "filter/where_not_null",
                [],
            );
        }
        for column in constant_columns(&parts) {
            out.derive(
                Fact::FunctionalDependency(FunctionalDependencyFact {
                    scope: all_rows.clone(),
                    determinant: Vec::new(),
                    dependent: vec![column],
                    determinant_matching: Matching::NullSafe,
                }),
                "filter/constant_column",
                [],
            );
        }
        if let Some(columns) = &s.deduplicate {
            if !columns.is_empty() {
                out.derive(
                    Fact::Unique(UniqueFact {
                        scope: all_rows,
                        columns: columns.clone(),
                        matching: Matching::NullSafe,
                    }),
                    "filter/distinct",
                    [],
                );
            }
        }
    }
}

/// `GROUP BY`: one output row per distinct key tuple.
///
/// Creates `unique(keys)` (null-safe, as `GROUP BY` groups `NULL` together) and
/// `keys -> everything else`, and carries a fact only when every column it reads is a selected
/// key. Facts about aggregated columns stop: an aggregate of a unique, non-null or bounded
/// column is a different value.
///
/// Rule names: `group/key_unique`, `group/key_determines`, and `group/<kind>` for carried facts.
#[derive(Clone, Copy, Debug, Default)]
pub struct GroupRule;

impl PropagationRule for GroupRule {
    fn name(&self) -> &'static str {
        "group"
    }

    fn handles(&self, step: &Step) -> bool {
        matches!(step, Step::Group(_))
    }

    fn propagate(&self, step: &Step, inputs: &[InputFact], out: &mut Outcome) {
        let Step::Group(s) = step else { return };
        // Only keys that are plain input columns and selected can carry facts: a fact about
        // key `a` is about every value of `a`, which is exactly what the output rows hold.
        let map = ColumnMap::from_pairs(
            s.keys.iter().filter_map(|k| match (&k.source, &k.output) {
                (Some(src), Some(o)) => Some((src.clone(), o.clone())),
                _ => None,
            }),
            "is not a selected grouping key",
        );
        let carry = Carry {
            input: &s.input,
            output: &s.output,
            map: &map,
            effect: RowEffect::Grouped,
            rule: "group",
        };
        for f in inputs {
            carry.carry(&f.id, &f.fact, out);
        }

        let all_rows = Scope::all(s.output.clone());
        let selected: Vec<Column> = s.keys.iter().filter_map(|k| k.output.clone()).collect();
        let every_key_selected = s.keys.iter().all(|k| k.output.is_some());
        if !every_key_selected {
            // `GROUP BY a, b` selecting only `a` repeats `a` across groups: no uniqueness.
            return;
        }
        let mut key_columns: Vec<Column> = Vec::new();
        for c in selected {
            if !key_columns.contains(&c) {
                key_columns.push(c);
            }
        }
        if !key_columns.is_empty() {
            out.derive(
                Fact::Unique(UniqueFact {
                    scope: all_rows.clone(),
                    columns: key_columns.clone(),
                    matching: Matching::NullSafe,
                }),
                "group/key_unique",
                [],
            );
        }
        // With no keys the whole input is one group and one row comes out: every column is
        // trivially determined by the empty determinant.
        let dependent: Vec<Column> = s
            .aggregates
            .iter()
            .filter(|c| !key_columns.contains(c))
            .cloned()
            .collect();
        if !dependent.is_empty() {
            out.derive(
                Fact::FunctionalDependency(FunctionalDependencyFact {
                    scope: all_rows,
                    determinant: key_columns,
                    dependent,
                    determinant_matching: Matching::NullSafe,
                }),
                "group/key_determines",
                [],
            );
        }
    }
}

/// A conservative join rule: drops every fact on both inputs and says so. [`JoinRule`](crate::propagation::JoinRule)
/// is the default; register this one with
/// [`Propagator::with_rule`](crate::propagation::Propagator::with_rule) to opt out of join
/// reasoning.
#[derive(Clone, Copy, Debug, Default)]
pub struct JoinPlaceholderRule;

impl PropagationRule for JoinPlaceholderRule {
    fn name(&self) -> &'static str {
        "join/unmodeled"
    }

    fn handles(&self, step: &Step) -> bool {
        matches!(step, Step::Join(_))
    }

    fn propagate(&self, _step: &Step, inputs: &[InputFact], out: &mut Outcome) {
        for f in inputs {
            out.drop_fact(
                f.id.clone(),
                DropReason::JoinNotModeled,
                "joins are not modeled by the default rules; a join rule must decide what \
                 survives null extension, fanout and the join condition",
            );
        }
    }
}

/// Drops every fact on every input of an [`OpaqueStep`](crate::propagation::OpaqueStep), and any
/// step this crate does not know. Unknown over wrong.
#[derive(Clone, Copy, Debug, Default)]
pub struct OpaqueRule;

impl PropagationRule for OpaqueRule {
    fn name(&self) -> &'static str {
        "opaque"
    }

    fn handles(&self, _step: &Step) -> bool {
        true
    }

    fn propagate(&self, step: &Step, inputs: &[InputFact], out: &mut Outcome) {
        let (reason, detail) = match step {
            Step::Opaque(s) => (
                match s.kind {
                    OpaqueKind::Incremental => DropReason::IncrementalBoundary,
                    _ => DropReason::UnmodeledStep,
                },
                format!("{}: {}", s.kind.name(), s.detail),
            ),
            Step::Join(_) => (
                DropReason::JoinNotModeled,
                "joins are not modeled".to_owned(),
            ),
            other => (
                DropReason::UnmodeledStep,
                format!("no rule handles a `{}` step", other.kind_name()),
            ),
        };
        for f in inputs {
            out.drop_fact(f.id.clone(), reason, detail.clone());
        }
    }
}
