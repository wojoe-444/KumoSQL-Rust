# COUNT after joins (#167)

Removing an unused LEFT join preserves `COUNT(DISTINCT child_key)` even
when one child matches many parents. The same is false for `COUNT(*)`.
`Count.lean` imports `Join` unchanged and checks both claims for the finite
list model from #165. The aggregate is global, with no post-join filter,
grouping or other use of parent columns.

## Reuse and new proofs

`countStar` takes the length of the actual row list, including null-extended
rows. Three proofs reuse the existing row equalities directly. For removal,
the new `countStarChildOnly` uses `List.length_map` to bridge from joined
rows to their projection without assuming that projection is injective.

| New theorem | Sufficient matches per child occurrence | Imported theorem |
| --- | --- | --- |
| `countStarLeftToInner` | At least one (`Covered`) | `leftToInner` |
| `countStarRemoveLeft` | At most one (`AtMostOne`) | `removeLeft` |
| `countStarRemoveInner` | Exactly one (`ExactlyOne`) | `removeInner` |

`countKey` drops NULLs but keeps duplicates. `countDistinct` instead counts
the keys accumulated by inserting each non-NULL key only if absent.
`distinctKeysSpec` proves that the result contains no duplicates and has
exactly the input's non-NULL keys. `countDistinctNull` shows that adding a
leading NULL has no effect.

Neither imported join-removal equality handles unrestricted fanout. The new
`foldLeftRows` looks inside `leftRows`: zero matches emit one copy of the
child key, and a positive number emit that many copies. For any keys already
seen, inserting the same key again changes nothing. `countDistinctRemoveLeft`
applies that fact by induction over children, including repeated and NULL
children. It needs neither coverage nor uniqueness. This also works with
`activeParents parents` as the input, not a `WHERE` filter on joined rows.

Two checked witnesses distinguish the operations:

- `duplicateWitness`: child `[0]`, two identical active parents with key 0.
  `AtMostOne` fails. Removing LEFT changes `COUNT(*)` from 2 to 1 while
  `COUNT(DISTINCT child_key)` stays 1. This makes the relaxation strict.
- `nullWitness`: child `[NULL]`, one active parent with a NULL key. SQL
  equality does not match them. LEFT retains one row, so `COUNT(*)` is 1
  while `COUNT(child_key)` and `COUNT(DISTINCT child_key)` are both 0.

## Local replay

From the directory containing `Count.lean`, use a fresh PowerShell session
with `$lean` set to the verified Lean 4.24.0 executable (see README). If
checking separate worktrees, set `$join` below to the absolute directory
containing #165's `Join.lean` instead. The tested Git blob was
`196aebe1d75d0bfa4f6146b21a4aeb2080a65c2f`. Only the new temporary directory
receives compiled files; it can be discarded after the session.

```powershell
$join = (Get-Location).Path
& $lean --version
$out = (New-Item -Type Directory -Path (Join-Path $env:TEMP (New-Guid))).FullName
$env:LEAN_PATH = $out
(Measure-Command {
  & $lean -DwarningAsError=true -R $join -o "$out/Join.olean" "$join/Join.lean" | Out-Host
  if ($LASTEXITCODE) { throw 'Join failed' }
}).TotalSeconds
1..3 | ForEach-Object {
  (Measure-Command {
    & $lean -DwarningAsError=true Count.lean | Out-Host
    if ($LASTEXITCODE) { throw 'Count failed' }
  }).TotalSeconds
}
```

On Windows x64, building `Join.olean` took 2.32 s. Three fresh processes
checking `Count.lean` with that module took 2.62, 2.39 and 2.15 s wall time,
excluding toolchain setup. All exited 0. `#print axioms` for every new theorem:

| Theorems | Dependencies |
| --- | --- |
| `countStarLeftToInner`, `countStarChildOnly`, `countStarRemoveLeft`, `countStarRemoveInner` | `propext` |
| `distinctKeysSpec`, `foldLeftRows`, `countDistinctRemoveLeft` | `propext`, `Quot.sound` |
| `countDistinctNull`, `duplicateWitness`, `nullWitness` | None |

## Maintenance check

The first clean check took about 2.5 minutes of agent time from claim,
including one correction to supply `Prod.fst` to `List.length_map`. The
three COUNT(*) rewrites needed no new join induction. The DISTINCT proof
depends on the representation of matches and the order of list traversal;
changing those may require reworking both `foldLeftRows` and the outer
induction even if the SQL result stays the same.

To test the cost of losing deduplication, continue in the same session:

```powershell
$OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$source = Get-Content Count.lean -Raw -Encoding UTF8
$mutant = $source.Replace('seen.insert key', 'key :: seen')
if ($source -eq $mutant) { throw 'Mutation not applied' }
(Measure-Command {
  $mutant | & $lean -DwarningAsError=true --stdin | Out-Host
  if ($LASTEXITCODE -ne 1) { throw 'Expected rejection' }
}).TotalSeconds
```

Lean rejected this in 2.00 s at `distinctKeysSpec`, `foldLeftRows` and
`duplicateWitness`. In particular, the duplicate case now counts 2 instead
of 1. Repair is one expression change back to insertion and a clean replay;
the stdin test leaves the source untouched. This is not a maintainer trial.

Counts are mathematical `Nat` values. For a bounded SQL result type, a
separate check must establish representability or model overflow and error
behavior, including intermediate aggregation. The proofs do not validate
SQL binding, engine execution, Rust verdicts or certificates. No integration
or build dependency follows from this experiment.
