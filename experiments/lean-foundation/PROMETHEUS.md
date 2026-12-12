# Explicit rows for Prometheus (#210)

`Prometheus.Explicit.refines` proves exact projected list equality for every
database and source, including nested non-null filters. It needs no contracts.
The shared INNER join retains each matching customer occurrence. The LEFT join
probes that customer, not the original order, against tags with activity TRUE.
This right-only eligibility filter is part of matching, not a post-join WHERE.
Absent tags produce one padded row. Only then do we discard both right sides.

`replay` transports `checkSound` to those rows for every accepted trace,
preserving output schema and all modeled value multiplicities when the used
facts hold. This reuses the original output semantics. It does not validate
the facts, SQL translation, evaluation errors, or BigQuery execution order.
List equality pertains to these traversals, not to ordered SQL observations.

`eliminateTags` proves an exact criterion for any fixed total order-row
projection under bag comparison: every order-referenced key **with a matching
customer** has at most one active tag. The original `oneActive` also checks
orphans. This is sufficient but unnecessarily strong without coverage.
Each surviving row emits at least once, so even a constant projection cannot
hide extra matches. This argument does not apply to DISTINCT or to deleting
the customer join, which can both drop and multiply orders. The replay
checker and its required facts are unchanged.

`findOrder` scans orders for a non-null key with a customer and multiple
active tags. `searchExact` makes absence of a witness equivalent to bag
agreement. On success, apply `shrink` to the returned order. `minimal`
proves the resulting tables are sublists of the originals: one order, one
customer and two active tags. The projected order occurs once versus twice.
Every failing database needs at least four input occurrences in total.
This is an unrestricted minimum, not a claim that shrinking preserves any
extra application constraints. The search scans the customer and tag lists
per non-null order; it need not materialize either join.

`unconditional` classifies all eight modeled outputs across all databases.
Only `distinctPair`, `groupKey` and `distinctKey` admit unconditional tag
elimination. `sameSupport` proves the existence of a matching order is
unchanged for any total predicate. For each remaining output, the four-row
witness changes a multiplicity or count. This is a universal classification,
not a claim of disagreement on each database.

`supportOnly` compares four values on the same four-row separator instead of
matching output names: NULL, the pair (NULL, NULL), count 1 and text `x`.
Removing each probe separately breaks the reverse implication of
`unconditional` for `orderId`, `pair`, `countKey` or `payload`, respectively.
The finite test decides this particular family because Lean proves the
converse for every modeled output; it is not a general SQL equivalence test.

`discover` returns the least set of required facts for each output. `weakest`
proves that any conjunction of the five Prometheus facts suffices exactly
when it contains this set. The three support observations require nothing;
the other five require `oneActive`. The same four-row separator satisfies all
four alternative facts simultaneously. This is minimality within the existing
fact vocabulary: `survivingBound` is weaker but is not a selectable fact.

Run from `experiments` with Lean 4.24.0 in a fresh shell. Use a private
directory because other experiments also define modules called Replay.

```sh
export LEAN_PATH="$(mktemp -d)"
for module in lean-joins/Join lean-joins/NullTruth lean-foundation/Rows conditional/prometheus/Replay; do
  lean -j1 -DwarningAsError=true -o "$LEAN_PATH/${module##*/}.olean" "$module.lean" || exit 1
done
lean -j1 -DwarningAsError=true lean-foundation/PrometheusBridge.lean
```

Expect 14 bridge axiom reports (standard axioms only) and 13 passing guards.
To challenge the guards independently, retain imports, definitions and guards
but omit theorems and axiom reports in a scratch copy. Change one definition
at a time: swap either join kind, admit all tags, deduplicate customers or
tags with `eraseDups`, or replace the non-null filter predicate with `true`.
Guards 2, 3, 3, 4, 4 and 6 respectively must fail. These controls are not
the proof of refinement.
