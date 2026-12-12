# Bag observation (#201, lane B)

`BagObservation.lean` uses `List.Perm` directly. In `JoinTrial.BagObservation`:

- `perm_iff_multiplicity` specializes Lean's `List.perm_iff_count`: every
  payload has the same multiplicity. Equality must be lawful. `perm_iff_countP`
  quantifies over all Boolean tests instead and needs no equality instance on
  the rows (in particular, `Joined`). Its converse uses classical equality to
  select singleton tests.
- `perm_iff_support_counts` reduces the check to `xs ++ ys`.
  `separatingPayload?` scans those candidates, recounting each in both bags
  (quadratic worst case). It returns `none` exactly for permutations. Otherwise
  the payload occurs in at least one input and has unequal counts. For `Key`,
  `some none` witnesses a difference in NULL multiplicity. This is payload
  equality, **not** SQL `=`. Reordering may change which witness is first.
- Selection and projection use `List.Perm.filter` and `.map`. `where_project_perm`
  uses `NullTruth.holds`; `innerRows_perm` connects it to `hits` via `holds_eq3`.
  `flatMap_perm` handles independent outer and per-row permutations. LEFT
  preserves the empty-match case, including its single padding row. Both joins
  preserve full bags, arbitrary projections and `childOnly` under independent
  child and parent permutations, without coverage or uniqueness assumptions.
- `unionAll_perm`, `distinctKeys_perm` and `counts_eq` use the existing
  `BagUnion` and `Count` models. `distinctKeys` omits NULL, as in the model's
  `COUNT(DISTINCT key)`; it is not SQL `SELECT DISTINCT` on nullable rows.

The controls prove that `[NULL,1,1,2]` and `[NULL,2,1,2]` agree on all three
counts and the distinct key list yet disagree at `1`; projecting just the child
can hide padding versus a real match; and a right-only NULL is detectable.
These are finite lists and pure, total functions. There is no order guarantee,
SQL lowering, dialect validation, or production assurance.

## Offline replay

From the repository root in a fresh PowerShell session with Lean 4.24.0
already available (or set `$lean` to its absolute executable path):

```powershell
$lean = 'lean'
$env:LEAN_PATH = (New-Item -ItemType Directory -Path (Join-Path $env:TEMP ([guid]::NewGuid().ToString()))).FullName
$env:LEAN_PATH
$source = 'experiments/sql-foundations/bags/BagObservation.lean'
foreach ($name in 'Join','BagUnion','Count','NullTruth','BagObservation') {
  $path = if ($name -eq 'BagObservation') { $source } else { "experiments/lean-joins/$name.lean" }
  & $lean -j1 -DwarningAsError=true -o "$env:LEAN_PATH/$name.olean" $path
  if ($LASTEXITCODE) { throw "Failed: $name" }
}
```

The last module prints the axiom dependencies of all 22 declarations. The
observed union was `propext`, `Classical.choice`, `Quot.sound`; the executable
search itself had none. The printed temporary directory holds the compiled
modules for subsequent `import BagObservation`; remove it when finished.

### Negative replay

In the same session, run each mutation separately against the original text
via standard input. Expect unsolved goals for right-only payloads and for the
length proxy, and a type mismatch for replacing one projected LEFT by INNER.
For the latter, one child and no parents gives one padded row versus zero.

```powershell
$OutputEncoding = [Text.UTF8Encoding]::new($false)
$text = Get-Content -Raw -Encoding UTF8 $source
$edits = @(
  @('(xs ++ ys).find?', 'xs.find?', 'unsolved goals'),
  @('fun payload => xs.count payload != ys.count payload', 'fun _ => xs.length != ys.length', 'unsolved goals'),
  @("((leftJoin children' parents').map project)", "((innerJoin children' parents').map project)", 'Type mismatch')
)
foreach ($edit in $edits) {
  $changed = $text.Replace($edit[0], $edit[1])
  $errors = $changed | & $lean -j1 -DwarningAsError=true --stdin
  if (!$LASTEXITCODE -or !($errors -match $edit[2])) { throw "Unexpected result for $($edit[0])" }
}
```
