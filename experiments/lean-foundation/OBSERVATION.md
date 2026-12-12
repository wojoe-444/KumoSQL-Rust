# Observing padded rows (#207)

`GuardBridge.lean` compares a filtered INNER with a filtered LEFT. `present`
tests the outer option, not a nullable payload field. Filtering LEFT by
presence recovers INNER exactly in this traversal. Guarding a partial body
with that test therefore preserves all selected errors and duplicate rows.

`guard_removal_iff` characterizes omitting the guard on a fixed input. Either
a matched error already aborts both plans, or every padded row must return
FALSE or UNKNOWN. A padded error alone changes success to failure. A padded
TRUE strictly increases length even under a constant projection. For all
inputs, `universal_removal_iff` eliminates masking by testing one probe and
no parents. No key uniqueness, coverage or injectivity is required.

Assume finite lists, total nullable equality, deterministic predicates, a
single indistinguishable abort and a common total row-wise projection.
This is not an evaluation-order guarantee for SQL AND or a lowering proof.
`distinct_collision` shows why fixed projections followed by DISTINCT are
excluded: probes 0 and 1 against parent 1 yield two versus one copies of 0,
but deduplication leaves just one on either side.

`DistinctBridge.lean` instead observes DISTINCT by membership of projected
values, keeping abort separate from every successful result. For a fixed
projection, `distinct_removal_iff` proves the exact replacement condition:
either a matched error aborts both, or no padding errors and every passing
padded row projects to a value already produced by a passing matched row.
The generic `support_restrict_iff` works for any Boolean restriction.
Output equality must represent the intended grouping identity; this does
not establish a concrete SQL encoder, collation, or deduplication algorithm.

`ObservationBridge.lean` exposes only the probe key and optional parent.
All LEFT predicate counts agree for every parent bag iff the probe key bags
agree: empty parents already reveal the latter. INNER hides NULL probes.
Neither observation recovers other probe fields.

## Offline replay

From this directory, using Python 3 and a trusted Lean 4.24.0 executable:

```text
python -SB replay_observation.py --lean /absolute/path/to/lean
```

The runner copies the sources below into a fresh temporary directory,
builds one module at a time, then imports the results and queries a fixed
list of 19 declarations. It checks the reported axiom dependencies, not
the intended meaning of each statement. It also checks six concrete claims
and requires Lean to reject each negation as false at its expected line.
These checks depend on Lean's diagnostic format. The temporary directory
is removed on normal exit. The separate source mutations below are manual.

The runner also searches 64 rules per observation: optional retained-error
masking plus any conjunction of five conditions on excluded rows. Cost is
the number of selected conditions plus one for masking. The 969 multisets
of up to three occurrences vary gate, predicate outcome and projected bit.
Each occurrence can represent a separate row. The search prints a smallest
counterexample by row count for deleting each winning premise.

`MinimalObservation.lean` proves a lower bound independent of that sample.
Even for projection to Unit, six inputs force any rule correct on all lists
to cost at least three, with a unique cost-three choice per observation.
`attained` checks both choices. Replay checks the generated bits against
these choices and the emitted general statements for arbitrary projections.
This does not optimize over other grammars or costs.
`python -SB discover_observation.py`
prints the inferred statements without checking them. Integrated replay
requires Lean to verify both emitted statements using the general restriction
lemmas. This rediscovers conditions, not proof tactics. Python's translation
and the choice of features are not themselves verified by Lean.

From `experiments/` in a fresh shell with Lean 4.24.0, set `LEAN_PATH` to
an empty absolute temporary directory. Compile these modules in order with
`lean -j1 -DwarningAsError=true -o <temp>/<basename>.olean <path>.lean`:

```text
lean-joins/Join
lean-joins/NullTruth
lean-joins/Count
lean-joins/BagUnion
lean-foundation/Rows
lean-foundation/TrialBridge
sql-foundations/bags/BagObservation
sql-foundations/errors/GuardedErrors
lean-foundation/ObservationBridge
lean-foundation/GuardBridge
lean-foundation/DistinctBridge
lean-foundation/MinimalObservation
```

The last four modules print 19 audits. Expect only standard axioms
(`propext`, `Quot.sound`, `Classical.choice`) or none. In separate scratch
copies replace `whereBag (guarded` with `whereBag (eagerAnd`, or replace
`if row.2.isSome` with `if row.2.isNone`. Both must fail `padding_error`.
The temporary compiler outputs can be discarded after replay.
