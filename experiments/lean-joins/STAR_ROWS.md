# Projecting after repeated joins (#211)

`StarRows.lean` keeps the original root and a newest-first list of optional
parents. INNER and LEFT add one slot per emitted row, with `none` for padding.
SEMI and ANTI test existence without adding a slot. Every probe reads only the
unchanged root key. Repeated references choose matches independently from the
same fixed parent list. The `active` field is payload, not a filter.

`projected` proves that even from arbitrary intermediate histories, projecting
the final roots gives one block per input occurrence, with the exact length
computed by `StarDecision.weight`. The list order follows this interpreter;
the decision problem observes only bags.

`singleton_iff` reduces universal agreement to equal weights on valid singleton
roots. `sound` requires no domain assumptions. `uniform_iff` proves the exact
condition for both directions across **all** arities, contracts and plan pairs:
the root key must realize NULL and at least one non-NULL value. `realizeAt`
builds every admitted non-NULL count vector using copies of that available key;
the canonical 0 need not exist. Parent tables are unrestricted except for the
modeled facts.

Without NULL, inclusion makes SEMI equivalent to identity on available roots.
Without any non-NULL key, ANTI equals identity even with no facts. The general
decider rejects both pairs. These witnesses establish necessity for uniform
agreement, not for any particular pair.

`restricted` handles all four domains by skipping impossible probes. Its two
flags say whether the root type can realize NULL and whether it can realize
any non-NULL key. They describe possible roots, not a sample of observed rows.
`restricted_iff` requires `Exact` evidence for both flags. Without that evidence,
disabling a possible class could hide a counterexample. For the empty root type
all plans agree. For NULL-only roots only the zero-hit probe matters, unless
the contract also excludes NULL. For concrete roots `probes_complete` covers
all legal match counts. All cases still allow arbitrary common root projections.

`inferDomain` answers the reverse question: for fixed facts and plans, which
root classes may occur without breaking equivalence? `weakestDomain` proves
agreement exactly when the actual domain is contained in the inferred one.
These are restrictions on possible keys, not inferred facts about stored data.
For example, inclusion makes SEMI redundant only on concrete roots; uniqueness
makes LEFT redundant on both classes. An empty inferred domain permits only
empty root inputs. A class excluded by the contract itself is vacuously safe.

A singleton length difference survives even a constant
projection. On a fixed input this reasoning fails: with roots 0 and 1 and hits
only for 0, SEMI and ANTI select different roots but both emit one constant.

No result covers parent-dependent probes, observable histories, DISTINCT,
partial expressions, SQL lowering, or warehouse execution. For example, after
LEFT on an empty table a later INNER on the padded key cannot match, whereas
an INNER on the original non-null key can.

## Bounded cross-check

Lean evaluation of `inferDomain` and independent explicit join enumerations
agreed on 170,528 decisions. This checks the implementation on finite inputs;
the general result comes from `weakestDomain`, not the enumeration.

To reproduce the comparison, iterate masks 0 through 31 (bits 1, 2, 4, 8, 16
for nonNull, included 0, included 1, unique 0, unique 1), then first plan,
then second plan, including equal plans. Order the 73 plans by length 0 to 2,
then lexicographically over INNER 0, INNER 1, LEFT 0, LEFT 1, SEMI 0, SEMI 1,
ANTI 0, ANTI 1. For each singleton root (NULL or 7), compare projected bags
over all valid pairs of tables with 0 to 2 copies of key 7 per table. Adding
unrelated key 11 and NULL controls did not change the results. Inclusion
constrains concrete roots only; a forbidden NULL root agrees vacuously.

Encode agreement as one ASCII digit (add 1 for NULL and 2 for key 7).
Digits 0 through 3 occurred 29,564, 107,420, 5,380 and 28,164 times respectively.
SHA-256 of the concatenated digits without separators or trailing newline:
`c5fcb6cbe1d3ca1ccdcc595163343021d727d5c9755e39212a6be6be0fca655c`.

## Offline replay

From this directory with Lean 4.24.0 on PATH, in a fresh POSIX shell:

```sh
set -eu
export LEAN_PATH="$(mktemp -d)"
for module in Join SemiJoin StarDecision; do
  lean -j1 -DwarningAsError=true -o "$LEAN_PATH/$module.olean" "$module.lean"
done
lean -j1 -DwarningAsError=true StarRows.lean
```

This leaves three compiled modules in the temporary directory. Check the fifteen
StarRows audits for only `propext`, `Classical.choice`, and `Quot.sound`.
On separate copies, replace `hit.2 :: row.history` with `none :: row.history`
or `[hit.2]` (`freshChoices` must fail); replace `leftRows` with `innerRows`
(`padding`); or invert only the SEMI branches (`collision`). Check for the
named false proposition, not merely a nonzero exit code. In `enabled`, forcing
either flag to either constant must also break `domainControls`.
Likewise, replacing either component of `inferDomain` by either Boolean
constant must break `inferenceControls`.
