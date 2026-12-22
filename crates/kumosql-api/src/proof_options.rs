//! Proof options that several requests share. Each is converted into the engine's own options by
//! destructuring it, so a new field does not compile until every conversion places it.

/// `--congruence` and `--shared-choice`: a second way to prove an edit, for `minimize`, `reduce`,
/// `verify`, `apply-plan`, `plan-refactor` and `consolidate`. Both are off by default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CongruenceArgs {
    /// Also prove a changed query by congruence when the whole-query proof fails: the changed
    /// subtrees, each proven, plus an identical context (see
    /// [`kumosql_prover::prove_by_congruence`]).
    pub congruence: bool,
    /// With `congruence`: state [`kumosql_prover::SHARED_CHOICE_ASSUMPTION`]. A proof resting on
    /// it is reported but no admission category authorizes it.
    pub shared_choice: bool,
}
