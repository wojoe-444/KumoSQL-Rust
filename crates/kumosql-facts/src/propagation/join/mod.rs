//! Joins: coverage, multiplicity, null extension and grain.
//!
//! Two layers share one analysis:
//!
//! * [`JoinAnalysis`] answers questions about a [`JoinStep`] given the facts about its inputs:
//!   *does the join preserve grain? can it drop rows? can it duplicate rows? which facts support
//!   the answer, and which premise is missing if not?* Downstream analyses (explaining a failed
//!   comparison, tracing grain, reporting lost guarantees) query it directly.
//! * [`JoinRule`] is the [`PropagationRule`] that records the same conclusions as derivations in
//!   the [`FactGraph`](crate::FactGraph), with the exact premise ids, so `lost_without`,
//!   `explain` and `admit` work on them like on any other derived fact.
//!
//! # Vocabulary
//!
//! Join coverage and multiplicity are expressed with the existing facts; no new fact kind is
//! needed.
//!
//! | Meaning | Fact |
//! | --- | --- |
//! | each row of input `X` has at least one match (coverage) | premise: `Inclusion(X[scope].key ⊆ Y[scope].key)`, child columns non-null |
//! | the rows of `X` survive the join | conclusion: bag `Inclusion(X ⊆ output)` over the columns `X` supplies |
//! | each row of `X` has at most one match | premise: `Unique(Y, key)` within the rows the `ON` condition admits |
//! | the grain of `X` is preserved | conclusion: `Unique(output, key')` |
//! | the output grain under fanout | conclusion: `Unique(output, key_X ∪ key_Y)` |
//! | right rows of a left join are valid only when matched | conclusion: `RowPredicate(output, r.key IS NULL OR P)` |
//!
//! # Rules
//!
//! | Rule | Concludes | Needs |
//! | --- | --- | --- |
//! | `join/grain_preserved` | a key of `X` is a key of the output | the other input is unique on the join key, within the rows the `ON` condition admits |
//! | `join/unique_null_extended`, `join/unique_matched_rows` | the key, null-extended: `Sql`-matching over all rows, null-safe over the matched rows | as above, `X` is the null-supplying side |
//! | `join/pair_key_unique` | `key_X ∪ key_Y` is a key of the output (fanout grain) | a key on each input |
//! | `join/row_predicate`, `join/not_null`, `join/functional_dependency` | facts about `X` carry over, renamed | `X` is never null-extended (the join kind, or coverage collapsing the outer join), or the scope excludes null-extended rows |
//! | `join/row_predicate_guarded`, `join/not_null_guarded` | `g IS NULL OR P` | `X` can be null-extended and an equated column `g` is selected |
//! | `join/inclusion` | inclusions with `X` as child (bag becomes set under fanout) or as parent | parent: every row of `X` is kept |
//! | `join/rows_preserved`, `join/coverage`, `join/coverage_scoped` | bag `Inclusion(X ⊆ output)` | the preserved side of an outer join; coverage |
//! | `join/equi_key_not_null`, `join/equi_key_equal`, `join/on_condition`, `join/matched_inclusion` | the join condition holds in every output row | every output row is a matched pair |
//! | `join/equi_key_equal_guarded`, `join/on_condition_guarded` | the join condition holds in every matched row | an outer join |
//!
//! # Soundness boundaries
//!
//! * **Both sides are tracked.** Coverage (*at least one match*) and uniqueness (*at most one
//!   match*) are separate bounds for each input. A left join can duplicate left rows when the
//!   right side is not unique on the join key, and then no left key survives.
//! * **Null-extended facts are guarded**, never carried as stated, unless an inclusion proves
//!   no row is null-extended (the outer join is an inner join) or the fact's scope excludes the
//!   all-`NULL` row.
//! * **The actual predicate.** A guarantee must use exactly the equated columns of the join. A
//!   parent filter in the `ON` condition (`... AND c.active`) must be contained in the scope of
//!   the inclusion's parent: coverage against all customers does not cover active customers. A
//!   residual the loader could not model rules out every coverage claim and no uniqueness claim.
//! * **`NULL`.** `=` matches nothing on `NULL`. A SQL-matching inclusion exempts child tuples
//!   with `NULL`, so coverage also needs non-null child columns.
//! * **Inclusion is not uniqueness; mutual inclusion is not uniqueness.** Two inputs that both
//!   sit inside a shared spine are not thereby covered by each other. Inclusions are never
//!   composed.
//!
//! # Unsupported
//!
//! No transitive composition of inclusions; no non-emptiness fact (so cross joins keep nothing
//! row-preserving); no functional-dependency-based uniqueness of the matched side; equalities
//! other than `=`; semi and anti joins only as explicit [`JoinKind::Semi`](crate::propagation::JoinKind::Semi)
//! and [`JoinKind::Anti`](crate::propagation::JoinKind::Anti) steps (`NOT IN` is not one).

mod analysis;
mod conclude;

pub use analysis::{
    Cardinality, Extension, Finding, JoinAnalysis, KeyGrain, LowerBound, MatchBounds, Missing,
    MissingKind, OutputKey, Side, SideAnalysis, UpperBound,
};
pub use conclude::Conclusions;

use crate::propagation::rule::{InputFact, Outcome, PropagationRule};
use crate::propagation::step::Step;

/// Carries facts across a [`JoinStep`](crate::propagation::JoinStep) of any kind. See the module
/// documentation for the rules and their premises.
///
/// This rule is part of the default [`Propagator`](crate::propagation::Propagator); it replaces
/// the conservative [`JoinPlaceholderRule`](crate::propagation::JoinPlaceholderRule).
#[derive(Clone, Copy, Debug, Default)]
pub struct JoinRule;

impl PropagationRule for JoinRule {
    fn name(&self) -> &'static str {
        "join"
    }

    fn handles(&self, step: &Step) -> bool {
        matches!(step, Step::Join(_))
    }

    fn propagate(&self, step: &Step, inputs: &[InputFact], out: &mut Outcome) {
        let Step::Join(join) = step else { return };
        let analysis = JoinAnalysis::new(join, inputs);
        let conclusions = analysis.conclusions();
        for d in conclusions.derived {
            out.derive(d.fact, d.rule, d.premises);
        }
        for d in conclusions.dropped {
            out.drop_fact(d.fact, d.reason, d.detail);
        }
    }
}
