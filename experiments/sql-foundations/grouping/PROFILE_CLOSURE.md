# One witness per ordered profile pair (#218)

In the nullable integer model of #215, fix two non-null masks `L,R`,
visible slots `V` and guarded dependencies. Compute `C` by starting with
`V` and every slot absent from both masks. Repeatedly add the consequent
of each rule whose guard is contained in `L ∩ R` and whose determinant
is contained in the current set. Each changing pass adds at least one
slot. At most `width` changing passes are possible.

For **any** hidden set `H`, a pair with these profiles satisfying the
rules, agreeing on `V` and differing on `H` exists exactly when
`C ∩ (L △ R) = ∅` and `H` is not contained in `C`.

Every possible agreement set contains the seed by NULL-equal grouping
and contains each subsequent addition by the corresponding active rule.
Mixed-NULL slots cannot agree. Conversely, if no such slot is forced,
use the prescribed NULLs and assign zero to all present cells except
the second cell of jointly present slots outside `C`, where we assign
one. Agreement is exactly `C`. Closure ensures every active rule holds;
swapping rows preserves the constraints and self-pairs are trivial.
Thus the same pair witnesses every failing hidden set simultaneously.

Omitting jointly NULL slots is unsound even if they are not hidden:
with both rows NULL at `a`, an unguarded `a → b` forces agreement at
`b`. Independent slots and two available non-null values are essential
for the construction. A constant non-null column alone breaks it.
The criterion does not handle additional row restrictions or prove SQL
lowering. It removes value-pattern enumeration for a fixed profile pair,
not the cost of enumerating all policies.

Run `python -B profile_closure.py` here (Python 3.10+). The oracle uses
all ordered pairs over NULL, zero and one. It checks impossibility or a
realized least agreement set against every feasible pair, not merely a
count of conflicts. Counts are (requests, impossible requests, conflicting
hidden-set choices) over all ordered masks and visible sets:

- Two slots, every subset of 16 nontrivial singleton-consequent rules:
  `(4194304, 2904064, 600768)`.
- Three slots, at most two of 96 such rules:
  `(2384384, 1460228, 4001211)`.

These finite controls test Python separately. `ProfileClosure.lean` proves
`conflict_iff` for arbitrary widths against the `NullProfiles.test` predicate
with both profiles admitted. `forced` is the intersection of all closed
supersets of the seed. `closed` proves this intersection is itself closed;
`realizes` establishes exact agreement independently of the hidden slots.
`ProfileDecision.lean` implements synchronous saturation. The pending list
starts with all slots. Each changing pass strictly reduces its length, so
width plus one passes suffice, including the final stability check.
`free_iff` identifies the removed slots with `forced`, and `decision_iff`
proves that the executable Boolean result is equivalent to existence of a
conflicting pair. This does not verify the separate in-place Python loop.

From this directory with Lean 4.24.0 and `LEAN_PATH` exported to a fresh
temporary directory, run:

```sh
for mod in HiddenKeys RetainedKeys DependencyDecision GuardedDependencies NullProfiles ProfileClosure; do
  lean -j1 -DwarningAsError=true -o "$LEAN_PATH/$mod.olean" "$mod.lean" || exit 1
done
for mod in ProfileDecision WeakestPolicy PolicyGraph MaximalPolicies; do
  lean -j1 -DwarningAsError=true -o "$LEAN_PATH/$mod.olean" "$mod.lean" || exit 1
done
lean -j1 -DwarningAsError=true ClosurePolicy.lean
```

`closed` uses no axioms. `realizes`, `conflict_iff`, `free_iff` and `decision_iff` report only
`propext`, `Classical.choice` and `Quot.sound`.

`ClosurePolicy.lean` tests every ordered pair of admitted masks, including
self-pairs. `accepts_iff` connects this Boolean directly to bag equality
on all legal inputs under any common visible projection. `agrees_search`
proves equivalence to absence of a witness in the five-state search, not
equality of witness ordering. Both report the same three standard axioms.
This enumerates all masks before filtering; it is still exponential in width.

For a fixed profile pair, `buildSecond` computes the second row directly
from free slots. `build_eq` identifies it with the abstract construction.
`direct` proves both profiles and that the constructed rows pass the
counterexample test exactly when the conflict decision is positive.
This avoids enumerating value patterns for that pair. It does not eliminate
profile enumeration. `explain` scans admitted profiles in nested loops,
stopping at the first conflict without allocating the product. `firstConflict_eq`
proves it selects exactly the same pair as searching the full ordered product.
The worst case still tests every ordered pair. `absent` proves that
no witness is returned exactly for accepted policies. `explains` proves
legality and projected bag disagreement for each returned pair. The #219
deletion search uses this path rather than enumerating five-state pairs.

For a clean replay with Lean 4.24.0 on PATH, run `python -B replay_closure.py`.
It compiles 12 modules in temporary storage and checks 51 named axiom reports.
For each report the runner must reject omission, duplication, `sorryAx` and
a repeated dependency. These 204 controls mutate compiler output, not proofs.
The runner also compares both Lean algorithms with direct Python row enumeration on
35,072 two-slot policy requests. It verifies one legal separating pair for
each of 5,727 ordered conflicting profile requests against direct enumeration,
rejecting missing or duplicate evidence. The finite comparison is a regression
check, not proof of the encoding or the Python oracle.
