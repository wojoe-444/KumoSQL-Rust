# Deciding projected star joins (#181, M)

`StarDecision.lean` decides a universal question: for every finite database satisfying
the supplied facts, do the two plans return the same bag of child keys? In namespace
`JoinTrial.StarDecision`, call `equivalent facts first second` for a `Bool` or
`counterexample facts first second` for an `Option (DB n)`. `none` means equivalent.
On failure the result is a database, not a symbolic count assignment. Evaluate either
plan with `run db.tables db.children plan`.

## Language and facts

`Plan n` is any finite list of `(Kind, Fin n)` operations, including the empty plan.
The schema size `n` is arbitrary, including zero. A database has a list of nullable
natural-number child keys and `n` lists of `JoinTrial.Parent`. Reusing an index
means probing the same bag again, not a fresh independent relation. Every step
probes the original child key with `sqlEq`; NULL never matches, even against NULL.
The parent `active` field does not filter these probes. `step` calls `innerJoin` or
`leftJoin` and projects with `childOnly`, or calls `existsRows` (`.semi`) or
`notExistsRows` (`.anti`). Projection preserves duplicates. Equivalence uses
`List.Perm`, not just equal lengths.

`Valid` uses the predicates from `Join.lean` on the **input** database:

- `.nonNull`: no child key is NULL.
- `.included i`: each non-NULL child key occurs in parent `i`. NULL is exempt.
- `.unique i`: each non-NULL key occurs at most once in parent `i`, even for keys
  not present in the child bag. This does not restrict NULL parent rows.

An empty fact list makes no assumptions. There are no parent-to-parent joins,
parent-dependent later predicates, parent columns in the output, other comparison
operators, multiple child keys per occurrence, aggregation or DISTINCT. This is not
a SQL parser, a proof of a Rust implementation or a production rewrite rule.

## Why a linear number of probes suffices

1. `run_eq` proves an exact list identity from the row operators. Each input
   occurrence contributes a consecutive block. For a parent with `m` hits, the
   four factors are `m`, `max m 1`, `1[m > 0]`, `1[m = 0]` respectively. The block
   length `weight` multiplies these across the whole plan, including repeats.
2. For non-NULL children the facts give independent per-index bounds on hit
   counts. For each plan choose its baseline: zero for every index with an anti
   probe, one everywhere else. If the plan has nonzero weight at any legal vector,
   that baseline is legal and has weight one. Both plans supply baselines because
   one may be identically zero, e.g. EXISTS and NOT EXISTS on the same index.
3. At each baseline, change just one index to 0, 1 or 2. Skip illegal samples.
   `positive_axis` factors the weight on a positive axis as its value at one
   times `m ^ degree`, counting INNER and LEFT references to that index. Agreement
   at one handles a zero coefficient; otherwise agreement at two fixes the degree.
   When uniqueness forbids two there are no larger legal counts to prove.
4. `splice` exchanges one coordinate between two products. With both baseline
   weights one, agreement extends one coordinate at a time to any legal vector.
   `probes_complete` uses this argument from whichever plan is live at that vector;
   if neither is live, both weights are zero. A separate all-zero probe handles
   the NULL child when permitted, regardless of inclusion.
5. `candidate_count` proves exactly `6*n + 3` candidates before admission checks,
   including duplicates. `realize` uses one child and copies of a matching parent
   at key zero, or one NULL child with empty parents. `counterexample_some` proves
   validity and different projected bags for every returned witness. `small_model`
   proves that inequivalence is equivalent to such a small separation: at most
   two rows per parent, and **at most one** parent with two rows.

`equivalent_iff` and `equivalent_false_iff` connect the executable answer to
universal equivalence and to the actual returned witness. The candidate bound is
not a runtime bound: list membership, checking facts, computing arbitrary-precision
products and constructing vectors cost work. The decision procedure does not
materialize join results; replaying them can take exponential space.

## All minimal sufficient contracts

`StarDecisionContracts.lean` adds `minimalContracts first second`. It enumerates
the subsets of the `2*n + 1` facts and keeps sufficient contracts that fail after
removing any one fact. This search is exponential in the schema size; use small
schemas. `strengthen` proves monotonicity, so checking single deletions suffices
for inclusion-minimality, not merely a greedy choice. `minimalContracts_sound`
checks every output. `minimalContracts_iff` characterizes membership after
canonicalizing any input list (order and repetitions do not matter).
`removal_witness` proves a concrete small counterexample is returned after each
necessary fact is deleted.

`sufficient_iff_contains` proves that a contract suffices **iff** it contains at
least one returned contract. Containment means membership of every fact, not a
list prefix or subsequence. The proof removes all occurrences of a redundant fact
at each step. The list strictly shortens until no deletion preserves equivalence;
canonicalization then puts the resulting minimum in the enumeration.

`minimalContracts_antichain` proves that no two output positions are comparable
by containment, ruling out even reordered duplicates. `minimalContracts_nodup`
gives list-level uniqueness. Two edge cases follow:

- `minimalContracts_empty_iff`: `[]` iff **no** contract in the vocabulary suffices.
- `unconditional_iff`: `[[]]` iff the plans are unconditionally equivalent.

`contracts_nonvacuous` gives a single nonempty database per schema satisfying
**every** contract simultaneously. `allOnes` has child `[0]` and exactly one
matching row in each parent. This guarantees a nonempty input, not nonempty
outputs: NOT EXISTS can discard that child.

## Worked checks

`StarDecisionExamples.lean` includes theorem examples by kernel reduction, executable
guards, and printable synthetic replays `(children, parentKeys, firstOutput, secondOutput)`.

- INNER on index 0 twice versus once: one child `0` and parent `[0,0]` return
  four versus two copies. Uniqueness suffices even without coverage.
- INNER versus LEFT: inclusion alone still admits a NULL child (zero versus one
  output). Non-nullness alone admits a missing key. Together they suffice.
- NOT EXISTS on both 0 and 1 versus an always-empty plan: the two minima are
  `{nonNull, included 0}` and `{nonNull, included 1}`. Either inclusion kills one
  anti probe for every non-NULL child. Both would leave a NULL child alive.
  Filtering the two minima by `[included 1, unique 1, nonNull, included 1]`
  retains just `[nonNull, included 1]` despite the reordering and repeated fact.
- The 100-step guard compares repeated INNER with one INNER and 99 LEFTs on
  the same index. It does not expand `2^100` output rows.

## Reproduce offline

Run from `experiments/lean-joins` in a fresh PowerShell session with portable
Lean 4.24.0. This writes compiled modules only to a new private temporary directory;
it leaves that directory for inspection. No Lake, mathlib, Cargo or network access.

```powershell
$lean = Join-Path $env:TEMP 'kumo-lean-6cc5ed6838/lean-4.24.0-windows/bin/lean.exe'
$env:LEAN_PATH = (New-Item -ItemType Directory -Path (Join-Path $env:TEMP ('StarDecision-' + [guid]::NewGuid()))).FullName
& $lean --version
foreach ($mod in 'Join','SemiJoin','StarDecision','StarDecisionContracts','StarDecisionExamples') {
  & $lean -DwarningAsError=true -o (Join-Path $env:LEAN_PATH ($mod + '.olean')) ($mod + '.lean')
  if ($LASTEXITCODE) { throw $mod }
}
```

All five modules passed. The eighteen new `#print axioms` checks report only
subsets of `propext`, `Classical.choice`, `Quot.sound`. The examples are not
assumptions of any decision or synthesis proof.

Negative controls, in the same session, mutate source in memory only:

```powershell
$OutputEncoding = [Text.UTF8Encoding]::new($false)
$src = Get-Content -Raw -Encoding UTF8 StarDecision.lean
foreach ($bad in $src.Replace('| .left, count => max count 1','| .left, count => count'),
                 $src.Replace('changeAt (baseline plan) idx 2]', 'changeAt (baseline plan) idx 1]')) {
  if ($bad -eq $src) { throw 'Mutation did not apply' }
  $bad | & $lean -DwarningAsError=true --stdin
  if ($LASTEXITCODE -eq 0) { throw 'Mutation unexpectedly accepted' }
}
$examples = Get-Content -Raw -Encoding UTF8 StarDecisionExamples.lean
$missing = $examples.Replace('.unique 1, .nonNull, .included 1]', '.unique 1, .included 1]')
if ($missing -eq $examples) { throw 'Mutation did not apply' }
$missing | & $lean -DwarningAsError=true --stdin
if ($LASTEXITCODE -eq 0) { throw 'Missing fact unexpectedly accepted' }
```

All three were rejected. Removing LEFT padding breaks the no-hit case in `step_one`.
Replacing the duplicate probe by another one-hit probe leaves the two-hit case
unproved in `from_live`; the repeated-INNER example explains why it matters.
Removing non-nullness from the redundant contract breaks the sufficiency example
and its filtered-minima guard: neither returned minimum is now contained in it.
