# Bag joins in Lean 4 (#164, lane A)

This is a standalone check of three sufficient conditions from #158. It does not
run as part of KumoSQL or change any verdict. Deleting this directory removes
the experiment.

## What the proofs say

`Join.lean` represents finite bags by lists of arbitrary length. A child is a
nullable natural key; a parent also has an activity flag. `sqlEq` tests whether
SQL equality is **true** for `ON`: even two NULLs do not match. Each occurrence
of a child emits one pair for each matching parent occurrence. LEFT emits a
pair with an absent parent when there are no matches. `childOnly` drops the
parent without deduplicating. The proofs establish list equality for every
input order, which suffices for bag equality but promises no SQL ordering.

| Theorem | Matches per input child | Equal outputs |
| --- | --- | --- |
| `leftToInner` | At least one | Full LEFT and INNER rows |
| `removeLeft` | At most one | Projected LEFT and original children |
| `removeInner` | Exactly one | Projected INNER and original children |

The first two proofs split on the matches for one child and induct over the
remaining children. The third composes them. Counts apply only to referenced
keys. A duplicate elsewhere need not matter.

For `ON child.key = parent.key AND parent.active`, filter the parents **before**
joining, not the joined rows afterward. As in #158, `Inclusion` ignores NULL
children. `coverageOfInclusion` therefore also needs `ChildNotNull`, and must
use inclusion in the eligible parents. `activeBound` shows that uniqueness of
non-NULL parent keys survives filtering, even with nullable children. Together
these facts give `filteredRewrites` by reusing all three theorems. Its combined
premises are not required for each result: uniqueness alone gives the filtered
LEFT removal via `removeLeft (activeBound unique)`.

## Local replay

Use the version in `lean-toolchain` (Lean 4.24.0), with no Lake project,
mathlib or download during checking. From this directory, set `$lean` to the
absolute path of the verified executable. For the Windows run, the only setup
was downloading the official [release](https://github.com/leanprover/lean4/releases/tag/v4.24.0)
asset `lean-4.24.0-windows.zip` from GitHub into a private temporary directory,
checking its published SHA-256 with `Get-FileHash` **before extraction**, then
extracting there. Expected digest:
`c2fcf1cba1089e526e184de2a6f6763a6e15596a2991f096dfacd4a6e3ce2cdd`.

```powershell
& $lean --version
Measure-Command { & $lean -DwarningAsError=true Join.lean | Out-Host }
if ($LASTEXITCODE) { throw 'Lean check failed' }
```

Three warm Windows x64 checks in fresh processes took 1.76, 1.63 and 1.60 s
wall time, excluding setup (about 32 s). All exited 0. `#print axioms` reported:

```text
'JoinTrial.leftToInner' depends on axioms: [propext]
'JoinTrial.removeLeft' depends on axioms: [propext]
'JoinTrial.removeInner' depends on axioms: [propext]
'JoinTrial.coverageOfInclusion' depends on axioms: [propext, Classical.choice, Quot.sound]
'JoinTrial.activeBound' depends on axioms: [propext, Classical.choice, Quot.sound]
'JoinTrial.filteredRewrites' depends on axioms: [propext, Classical.choice, Quot.sound]
'JoinTrial.inactiveCounterexample' depends on axioms: [propext]
```

## Mutation and repair

Weaken only the filtered corollary's inclusion premise, keeping the operators,
non-nullness and uniqueness intact. This PowerShell check uses stdin so the
working file stays unchanged:

```powershell
$OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$source = Get-Content Join.lean -Raw -Encoding UTF8
$mutant = $source.Replace('included : Inclusion children (activeParents parents)', 'included : Inclusion children parents')
if ($source -eq $mutant) { throw 'Mutation not applied' }
$mutant | & $lean -DwarningAsError=true --stdin
if ($LASTEXITCODE -ne 1) { throw 'Expected rejection' }
```

Lean rejected the `coverageOfInclusion` application in 1.79 s: it needed
inclusion in `activeParents parents`, not `parents`. A broken proof alone does
not refute the statement. `inactiveCounterexample` proves the failure: child
`[0]` and sole parent `[(0, false)]` satisfy the weakened premises. LEFT emits
one null-extended row, INNER emits none, and removing INNER returns `[0]`.
Unused LEFT removal still holds. Repair costs one premise edit, no changes to
the three proofs, and one clean replay.

## Scope and decision

The first checked model took roughly four minutes from claim, including setup
and two rounds of Lean errors. This is agent elapsed time, not a maintainer
estimate. The #158 Rust search finds minimal sets and small witnesses within
its bounds; this model removes the size bound but requires maintaining a
second semantics. It proves neither minimality nor that Rust identifies the
right keys, filters, unused columns or constraints. It handles no other SQL
expressions, type coercions or certificate bindings.

Stop at research for now. Compare an independent replay with lane B before
deciding whether to extend the trial. Reliance needs a separate decision after
a second operator family, an actual #106 replay rejecting premise, binding and
version tampering, and a maintainer-led semantic change costed against Rust-only
checks. None of those steps is implemented here.

## Combined research replay (#169)

From this directory with the pinned Lean already available, build a fresh
import directory and check all modules together (PowerShell). This writes
only temporary compiled modules; remove the printed directory after use.

```powershell
$env:LEAN_PATH = (New-Item -ItemType Directory -Path (Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString()))).FullName
$env:LEAN_PATH
$modules = 'Count','BagUnion','FilterPush','GroupUnique','NullTruth','Fanout','SemiJoin','KeyTransfer','GuardedFilter'
foreach ($name in @('Join') + $modules) {
  lean -DwarningAsError=true -o "$env:LEAN_PATH/$name.olean" "$name.lean"
  if ($LASTEXITCODE) { throw "Failed: $name" }
}
($modules | ForEach-Object { "import $_" }) -join "`n" | lean -DwarningAsError=true --stdin
if ($LASTEXITCODE) { throw 'Combined import failed' }
```

Inspect the printed axiom dependencies: only propext, Classical.choice and
Quot.sound appeared in the combined replay. These are model results, not
proofs of SQL parsing, lowering, Rust execution or certificate acceptance.

- BagUnion and SemiJoin distinguish bag permutation from list equality.
  Fanout shows why matching total counts cannot establish bag equality.
- FilterPush assumes total child predicates. NullTruth distinguishes FALSE
  from UNKNOWN before WHERE; neither module licenses reordering errors.
- GroupUnique keeps a first representative to model grouped keys, not a
  guarantee about arbitrary non-key output columns. KeyTransfer requires
  coverage of the actual filtered relation when joining against it.
- GuardedFilter uses unbounded integers. Its threshold implication applies
  to the same nullable integer expression; a replay checker must still
  establish column identity, literal range, projection and comparison mode.
