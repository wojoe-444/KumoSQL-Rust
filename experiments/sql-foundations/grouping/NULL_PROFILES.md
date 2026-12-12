# Conditional nullability (#215)

The separator from #214 is a positive case here. Suppose `v` determines `h`
when both rows have non-null `v`. Require each row to satisfy `h IS NULL OR
v IS NOT NULL`. Two rows with equal `v` either activate the rule or both
have NULL `h`. Dropping `h` from grouping is therefore safe. Without that
policy the pair `(NULL,NULL), (NULL,0)` separates the output bags.

`NullProfiles.lean` permits any Boolean function of the non-null flags of
one row. Mandatory slots, conditional requirements and mutually exclusive
profiles are examples. The only constraints between rows are the guarded
dependencies from #214. Slot equality groups NULL with NULL.

`findPair` enumerates five representatives per slot: `(NULL,NULL)`,
`(NULL,0)`, `(0,NULL)`, `(0,0)` and `(0,1)`. They preserve both presence
flags and equality at that slot. By `encoded` this works for arbitrary
nullable integers. By `covers` the search includes every encoded pair.
`decision` uses #213's `result_iff` to reduce any failed bag comparison to
a pair, then transports the policy, guards and tuple comparisons through
the encoding. `witness` proves the returned pair itself is a legal failing
input under any common total bag projection, even a constant one.

This reference search builds a list of size `5^width`. Use small widths.
It does not inspect SQL, infer policies or check metadata. It cannot model
arbitrary value predicates. For example, with `x <> 0`, empty visible slots
and hidden `x`, `(1),(2)` separates the bags but the unequal non-null state
uses zero. Comparisons must be between corresponding slots: `x <> y` also
breaks encoding for `(0,1),(0,2)` with visible `x` and hidden `y`.
Nor does this model constraints that require additional rows.

The `mixed` control permits presence masks `01011` and `01101`. Slot 1
determines slot 4 under either guard 2 or guard 3. With visible slots 0,1
and hidden slot 4, violations require opposite masks. Exactly two canonical
pairs separate the bags, and both use all five states. Removing even one
state from the shared alphabet loses every witness for this instance.

To reproduce with Lean 4.24, set `LEAN_PATH` to an empty temporary directory.
From this directory run `lean -j1 -DwarningAsError=true -o "$LEAN_PATH/$mod.olean" "$mod.lean"`
for `HiddenKeys`, `RetainedKeys`, `DependencyDecision`, `GuardedDependencies`,
then `NullProfiles` in order. The last module runs seven controls and prints
the axioms of the four theorems above.
