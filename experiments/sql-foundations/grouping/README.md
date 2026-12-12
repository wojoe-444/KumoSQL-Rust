# Grouping and TRUE matches (#201, lane G)

`GroupingEquality.lean` imports the existing `NullTruth` and `GroupUnique`
modules. The results in `JoinTrial.GroupingEquality` apply to all finite
`List Parent` inputs, including repeated copies of the same row.

- `same_group_iff`: two keys group together exactly when `eq3` is TRUE or
  both keys are NULL. A mixed NULL/value pair also gives UNKNOWN but forms
  two groups. `hits_length` counts every occurrence in a non-NULL bucket
  and zero for a NULL probe, regardless of the NULL bucket size.
- `bucketCount_group`: `GroupUnique.group` keeps one occurrence of each
  present key, NULL included. `groupingUnique_iff`, `group_eq_self_iff` and
  `group_perm_iff` show that grouping preserves the list (equivalently here,
  the parent bag) exactly under `ParentUnique` **and** at most one NULL row.
  The list conclusion uses the existing stable sublist property.
- `parentUnique_iff_hits_unchanged`: `ParentUnique` alone is necessary and
  sufficient to preserve every `hits` list. Two NULL rows distinguish the
  two criteria: grouping removes one, yet no probe could match either.
  This quantifies over all probes, not just keys in one child relation.

This is an offline model experiment, not SQL lowering or a warehouse check.
Keys are `Option Nat`; there is no coercion, collation, NaN, composite key or
aggregate semantics. The model keeps the first representative, not a promise
that SQL selects a particular payload or that payloads survive reordering.

## Replay

From the repository root in a fresh PowerShell session, point `$lean` at an
existing Lean 4.24.0 executable. This creates one temporary directory for the
compiled modules; keep it for the negative checks. No Lake or Cargo needed.

```powershell
$lean = Join-Path $env:TEMP 'kumo-lean-6cc5ed6838/lean-4.24.0-windows/bin/lean.exe'
$env:LEAN_PATH = (New-Item -ItemType Directory -Path (Join-Path $env:TEMP ([guid]::NewGuid().ToString()))).FullName
foreach ($name in 'Join','NullTruth','GroupUnique','GroupingEquality') {
  $dir = if ($name -eq 'GroupingEquality') { 'experiments/sql-foundations/grouping' } else { 'experiments/lean-joins' }
  & $lean -j1 -DwarningAsError=true -o (Join-Path $env:LEAN_PATH ($name + '.olean')) (Join-Path $dir ($name + '.lean'))
  if ($LASTEXITCODE) { throw $name }
}
```

All four modules exited 0 with Lean 4.24.0 (`797c613e`). The 12 local
`#print axioms` reports were: none for `mixed_unknown`; `propext` and
`Quot.sound` for `same_group_iff`, `repeated_null` and `single_null`;
those two plus `Classical.choice` for the other eight. No new axioms.

## Falsifying mutations

Run separately after the successful build. In order, these make NULL match
itself, group every non-FALSE comparison, drop the NULL exception in match
counts, allow repeated NULLs, prohibit even one NULL, and treat differing
payloads as distinct grouping keys. The last three use the inputs from
`repeated_null`, `single_null` and `repeated_value`. Expect exit 1 and **six**
`decide` reports that the proposition is false, not import or syntax errors.

```powershell
$OutputEncoding = [Text.UTF8Encoding]::new($false)
@(
  'import GroupingEquality'
  'open JoinTrial JoinTrial.NullTruth JoinTrial.GroupingEquality'
  'example : eq3 none none = .isTrue := by decide'
  'example : eq3 none (some 0) ≠ .isFalse → none = (some 0 : Key) := by decide'
  'example : (hits none [⟨none, true⟩]).length = bucketCount none [⟨none, true⟩] := by decide'
  'example : GroupingUnique [⟨none, true⟩, ⟨none, false⟩] := by unfold GroupingUnique; decide'
  'example : GroupingUnique [⟨none, true⟩] → bucketCount none [⟨none, true⟩] = 0 := by unfold GroupingUnique; decide'
  'example : GroupingUnique [⟨some 0, true⟩, ⟨some 0, false⟩] := by unfold GroupingUnique; decide'
) | & $lean -j1 -DwarningAsError=true --stdin
```
