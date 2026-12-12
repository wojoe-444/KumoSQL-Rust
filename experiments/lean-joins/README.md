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
