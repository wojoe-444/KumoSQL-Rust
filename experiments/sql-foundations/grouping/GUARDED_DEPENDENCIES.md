# Pairwise non-null guards (#214)

`GuardedDependencies.lean` extends #213. A rule `(G, X, Y)` requires equal
`Y` tuples whenever two rows agree on `X` and both are non-null throughout
`G`. Equality groups NULL with NULL. Every row must be non-null on `required`.
All other slots range freely over nullable integers, subject only to the rules.

`reduction` decides whether grouping on visible plus hidden slots and projecting
visible gives the same bag as DISTINCT visible on every admissible input,
under a common total projection. Run #213's search with just those rules whose
guards are subsets of `required`. An empty guard always qualifies.

`retained` proves the retained rules hold. On rejection, `witness` turns the
returned agreement mask into two rows. The first has zero on required slots
and NULL elsewhere. The second copies the first on the mask and uses one
elsewhere. Even a differing optional guard slot disables the cross-row rule:
the first row has NULL there. Each row agrees with itself. `agrees` transfers
the original mask's tuple equalities, preserving the counterexample.

This does not preserve the set of legal inputs. With no required slots and
guard `v` on `v → h`, the fixed rows `(0,0),(0,1)` violate the guarded rule
but satisfy the empty retained set. The universal rewrite still fails because
`(NULL,NULL),(NULL,1)` is a legal counterexample.

Adding `h IS NOT NULL ⇒ v IS NOT NULL` changes the answer. Equal non-null
`v` activates the rule; equal NULL `v` forces both `h` values to NULL. The
rewrite now holds, but the reduced search still rejects. Do not apply this
completeness claim to conditional nullability, arbitrary predicates, or
unverified warehouse constraints.

From this directory with Lean 4.24.0 and a fresh module directory:

```sh
set -eu
export LEAN_PATH="$(mktemp -d)"
for module in HiddenKeys RetainedKeys DependencyDecision; do
  lean -j1 -DwarningAsError=true -o "$LEAN_PATH/$module.olean" "$module.lean"
done
lean -j1 -DwarningAsError=true GuardedDependencies.lean
```

Check five guards and four dependency reports in the final module. Only
`propext`, `Classical.choice` and `Quot.sound` are permitted.
