# Guarded predicate movement (#201, lane E)

`GuardedErrors.lean` imports `NullTruth`. In `JoinTrial.GuardedErrors`, `some t`
is a successful `JoinTrial.NullTruth.Truth`, including `some .unknown`. Only
`none` is an error. `selectBranch` uses the THEN result only for TRUE and the
ELSE result for FALSE or UNKNOWN. An error in the test propagates. Branch
arguments are denotations: this does not make Lean function calls lazy.

`whereBag` returns `none` on any observed error, otherwise `some` of the rows
that pass `NullTruth.holds`, including duplicates. `keeps` alone would forget
errors. `SameBag` equates two failures or two successes related by `List.Perm`;
`whereBag_perm` proves independence from input enumeration. `whereBag_hits`
recovers `JoinTrial.hits` from nullable `eq3`; `eagerAnd_total` recovers the
two-filter law via `NullTruth.where_and`.

## Exact conditions

`guarded_sequential` equates `IF gate THEN body ELSE FALSE` in WHERE with
filtering by gate and then applying body only to survivors. `eagerAnd` demands
both results and uses `NullTruth.and3` on success. These are different plans,
not an assumption that ordinary AND evaluates either way. Even on success,
UNKNOWN AND TRUE returns UNKNOWN while the conditional returns FALSE. Their
WHERE decisions agree, not necessarily their scalar values.

* `hoist_iff`: on one bag, replacing the conditional with the eager plan is
  safe iff the original already fails or no FALSE/UNKNOWN gate hides a failing
  body (`Exposed`). A row with a TRUE gate and failing body can mask a newly
  exposed error elsewhere because both whole queries fail.
* `swap_iff`: exchanging the two sequential filters is safe on one bag iff
  both orders encounter an error or neither does. The witnesses need not be
  the same row. With two rows, each predicate can fail on one and return
  FALSE on the other; the orders agree on the pair but not the singletons.
* `hoist_all_iff` and `swap_all_iff`: for **every** input bag, no exposure
  is allowed, in the original direction for hoisting and in both directions
  for swapping. Singleton bags rule out cross-row masking. This does not
  require both predicates to be total.

This is a synthetic model of pure, deterministic, row-local predicates on
finite lists. It does not observe error identity, timing, evaluation counts,
side effects or partial output. It proves no SQL lowering, optimizer behavior,
dialect conformance or production safety, and adds no build dependency.

## Offline replay

From the repository root in a fresh PowerShell session, use an existing Lean
4.24.0 executable (set `$lean` to its absolute path if not on PATH). Only the
printed fresh temporary directory receives compiled modules. Remove it after
use. No Lake, Cargo, warehouse or network access is needed.

```powershell
$lean = 'lean'
$env:LEAN_PATH = (New-Item -ItemType Directory -Path (Join-Path $env:TEMP ([guid]::NewGuid()))).FullName
$env:LEAN_PATH
$lane = 'experiments/sql-foundations/errors'
foreach ($name in 'Join','NullTruth','GuardedErrors') {
  $folder = if ($name -eq 'GuardedErrors') { $lane } else { 'experiments/lean-joins' }
  & $lean -j1 -DwarningAsError=true --root=$folder -o $env:LEAN_PATH/$name.olean $folder/$name.lean
  if ($LASTEXITCODE) { throw $name }
}
```

All 28 named theorems have `#print axioms` checks. In the 4.24.0 replay the
only dependencies reported for this module were `propext`, `Quot.sound` and
`Classical.choice` (the last only for `whereBag_hits`). The nine `Controls`
theorems had no axiom dependencies.

### Negative mutations

After a clean replay, change one definition at a time in memory. Each run must
fail **inside the named control**, not just somewhere in the file. The cases
respectively misroute UNKNOWN, turn failure into empty success, reverse the
guard, suppress eager errors and ignore exposure under UNKNOWN. No mutated
source or compiled output is saved.

```powershell
$OutputEncoding = [Text.UTF8Encoding]::new($false)
$source = Get-Content -Raw -Encoding utf8 $lane/GuardedErrors.lean
function Mutate($before, $after, $control) {
  if ($source.IndexOf($before) -lt 0 -or $source.IndexOf($before) -ne $source.LastIndexOf($before)) {
    throw ('Expected one mutation site for ' + $control)
  }
  $lines = $source.Split([char]10)
  $start = 1 + [array]::IndexOf($lines, ($lines -like ('theorem ' + $control + ' *'))[0])
  if (!$start) { throw ('Missing control: ' + $control) }
  $end = $start
  while ($lines[$end].Trim()) { $end++ }
  $log = $source.Replace($before, $after) | & $lean -j1 -DwarningAsError=true --stdin 2>&1
  $rejected = $log | Where-Object {
    $_ -match '^<stdin>:(\d+):\d+: error' -and [int]$Matches[1] -in ($start..$end)
  }
  if (!$LASTEXITCODE -or !$rejected) { throw ('Mutation not caught by ' + $control) }
  'Caught by ' + $control
}
Mutate '| some .isFalse | some .unknown => no' '| some .isFalse => no | some .unknown => yes' branch_selection
Mutate 'if Fails pred rows then none' 'if Fails pred rows then some []' unknown_not_error
Mutate 'selectBranch (gate row) (body row)' 'selectBranch (body row) (gate row)' protected_duplicates
Mutate '| _, _ => none' '| _, _ => some .isFalse' false_not_protection_for_eager
Mutate '(gate row = some .isFalse ∨ gate row = some .unknown)' '(gate row = some .isFalse)' selected_error_masks_exposure
```
