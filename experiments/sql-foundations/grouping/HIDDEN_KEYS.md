# Hidden grouping keys (#212)

Compare `SELECT k FROM t GROUP BY k,h` with `SELECT DISTINCT k FROM t`.
Model a fixed finite input after projecting to pairs `(k,h)`. Each component
may itself be a tuple. Its equality must implement grouping equality, including
NULL with NULL (`Option Int` in the controls), not SQL predicate equality.

`dedup` keeps each last occurrence. Both plans observe unordered bags. By
`exactLaw`, they agree after any fixed common total row-wise projection exactly
when equal visible keys imply equal hidden keys in this input. `lengths` proves
why even a constant projection cannot mask a violation: the first plan returns
strictly more rows. A further DISTINCT would remove this distinction.

`clean` proves the executable `witness` returns none exactly on safe inputs.
`shrink` and `minimum` prove any returned pair is an order-preserving failing
sublist of minimum length. It need not be adjacent: `(NULL,0), (1,0), (NULL,1)`
requires skipping the middle row. Uniqueness ignoring NULL keys allows this
failure. Conversely, duplicate `(1,0)` rows violate uniqueness but are safe.

Run `lean -j1 -DwarningAsError=true HiddenKeys.lean` here with Lean 4.24.0.
Expect five guards and seven audits with only `propext`, `Classical.choice`
and `Quot.sound` allowed. Reversing the returned pair or searching for unequal
visible keys must break the guards. No SQL lowering, collation implementation,
warehouse execution, or inference from sampled data to all future inputs.

## Discovering which hidden keys to retain

`RetainedKeys.lean` compares grouping by `(k, full tuple)` with grouping by
`(k, selected slots)`. Both sides still output only a common projection of k.
`augmented` proves that adding deterministic slot readings to the original
group key does not change its representatives. `safe_iff` then reduces bag
agreement to the verified detector above. `discover_iff` characterizes exactly
the returned lists: candidate sublists that preserve the bag and have no
shorter preserving sublist of their own. Supply distinct candidate slots to
avoid repeated answers. Search is exponential, intended for small experiments.

In the four-row `mixed` example, one pair sharing k differs in slots 0 and 2;
another differs in slots 0 and 1. Both `[0]` and `[1,2]` are inclusion-minimal.
Keeping only shortest answers would lose the second alternative. `[]` as a
search result means no solution; `[[]]` means no hidden slot is necessary.

From this directory in a POSIX shell, replay with a temporary module directory:

```sh
set -eu
export LEAN_PATH="$(mktemp -d)"
lean -j1 -DwarningAsError=true -o "$LEAN_PATH/HiddenKeys.olean" HiddenKeys.lean
lean -j1 -DwarningAsError=true RetainedKeys.lean
```

The second file adds six controls and four audits. A separate finite check
compared the Lean search with direct grouping on all 4,845 bags of up to four
rows over `{NULL,1}` in each of four columns, testing all eight slot subsets.
All answers matched. This check does not establish a dependency on future data.
