# Child predicate pushdown (#209)

`pre` filters the children before expanding them. `post` filters the emitted
rows by the originating child. Both observe the same total projection. The
only failure outcome is one global abort, distinct from success with no rows.
All expressions are deterministic; expansion is total and preserves the child.

`fixed` proves that pushdown preserves the outcome exactly when an error on
any child implies an error on at least one child whose expansion is nonempty.
The two children need not coincide. `left_always` follows from padding.

`universal` quantifies over every partial predicate of an attribute. Each
attribute value occurring before expansion must still occur afterward.
`inner_classes` specializes this to nullable equality. Reading the whole child
requires every child to match. Reading a constant requires only one match for
a nonempty input: any error then aborts both plans. The necessity argument
uses a predicate isolating one attribute value; a narrower expression language
may not admit it. These are model results, not SQL evaluation-order guarantees.

`missing` searches the supplied finite input for a child with no surviving
representative of its attribute. `missing_none` proves that no witness means
all such predicates are safe on this input, not on future inputs. If the search
returns `some child`, `missing_some` proves that `isolate` separates the plans
under every total projection. It errors on that class and returns FALSE on all
others. With nullable children, `some none` is a witness, not search failure.
The reference search rescans children per candidate and may rebuild join blocks.

For an existing discrepancy, `shrink` instead selects `firstError` from the
original predicate. `retainError` preserves every successful truth value and
turns other error classes into FALSE. The same input still separates the
plans with just one error class. Zero classes cannot separate them by `fixed`.
This minimizes error support, not input size or predicate syntax. Without a
known discrepancy the first error might be masked and is not a witness.

`minimize_input` separately keeps the original predicate and expansion fixed.
The first erroring child alone still separates the plans, and `empty_safe`
rules out zero children. For unrestricted INNER inputs, `inner_empty_parents`
also allows dropping every parent: pre aborts and post succeeds with no rows.
This one-row minimum need not respect external database constraints. Nor does
singleton failure imply failure of a larger input: another error can mask it.

From `experiments` with Lean 4.24.0 in a fresh PowerShell session:

```powershell
$env:LEAN_PATH = (New-Item -ItemType Directory -Path (Join-Path $env:TEMP ([guid]::NewGuid().ToString()))).FullName
$env:LEAN_PATH
foreach ($mod in 'lean-joins/Join','lean-joins/NullTruth','sql-foundations/errors/GuardedErrors','lean-foundation/Rows','lean-foundation/Pushdown') {
  $name = Split-Path $mod -Leaf
  lean -j1 -DwarningAsError=true -o "$env:LEAN_PATH/$name.olean" "$mod.lean"
  if ($LASTEXITCODE) { throw $mod }
}
```

Remove the printed temporary module directory after use. Expect sixteen audit
lines for Pushdown using only propext, Classical.choice and Quot.sound.
The eighteen guards exercise unmatched errors, duplicate matches under a constant
projection, masking, empty success, LEFT padding, search with full and constant
attributes, the separating predicate and error shrinking. Change `some [0, 0]` to
`some [0]` or `some []` to `none` in a scratch copy; each must fail separately.
