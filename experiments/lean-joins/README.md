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

## Nullable anti-joins and outer guards (#182)

`NullableAnti.lean` compares `NOT IN` with bare `NOT EXISTS` using `corr AND cmp`.
For **given input bags**, the WHERE results agree exactly when, for each outer
row, any UNKNOWN comparison has a TRUE comparison in the same correlated
slice (`where_perm_iff`). Only TRUE correlations enter that slice. An empty
slice keeps the outer row, even if its key contains NULL.

The location of the truth test matters:

- `(NOT IN) IS NOT FALSE` expresses **bare NOT EXISTS** (`repair_scalar`).
  It turns UNKNOWN into TRUE, so it can admit rows the original WHERE drops.
- To preserve **original NOT IN in WHERE** without a premise, use null-aware
  `NOT EXISTS` with `corr AND (cmp IS NOT FALSE)` (`where_null_aware_corr`).
  Its scalar value is `(NOT IN) IS TRUE` (`is_true_null_aware`). For `(1,1)`
  against just `(NULL,NULL)`, `NOT IN` is UNKNOWN and this replacement is
  FALSE. Both drop the row, but a surrounding NOT keeps only the latter.

The concrete comparison is fieldwise equality on lists of nullable natural
keys. At equal arity a definite mismatch overrides an UNKNOWN field. An
all-NULL tuple is not a NULL value for the whole composite.

`OuterGuard.lean` asks when replacing LEFT with INNER in
`(A LEFT B ON p) RIGHT/FULL C ON q WHERE g` preserves the output bag for
**all input bags**, with fixed padding rows and total predicates testing TRUE.
For RIGHT, whenever `q a padB c` holds, `g` must reject both `(a,padB,c)`
and the replacement `(padA,padB,c)` (`right_iff`). FULL also requires rejecting
`(a,padB,padC)` for every `a`, even if `C` is empty (`full_iff`). These
conditions are sufficient and necessary for the universal law, not for one
database. Duplicates matter: two copies of `a = padA` can distinguish bags
even when a single copy looks identical to padding.

Neither module verifies a SQL dialect, coercions, error or volatile behavior,
or the translation from SQL to these predicates.

## Exact AVG under fanout (#182)

`ClassMean.lean` fixes a finite group and positive repetition counts. AVG is
unchanged for **every** class-constant nullable integer assignment exactly
when all represented classes have the same mean repetition count. For
classes A, B, A and counts 1, 2, 3 both means are 2. Changing the last count
to 2 changes the average of the B indicator from 1/3 to 2/5. This is not
necessity for a single observed payload. The result uses exact arithmetic,
not engine rounding, overflow behavior or verified extraction of counts.

## As-of joins over non-overlapping periods (#408)

`AsOf.lean` models the period-overlap check of `kumosql_checks::periods` and the
as-of join diagnosed by `kumosql_checks::asof`. Bounds are nullable integers; the
check reads a `NULL` start or end as open, and a join reads it either as open or
as never matching. `overlap_of_within` shows that two periods containing one
probe time overlap whenever at least one join edge is exclusive, without
assuming the periods are well formed. With key equality any symmetric and
transitive relation (SQL `=`), `atMostOne` bounds each probe row's matches by
one when no two rows of one entity overlap, and `leftRows_preserved` gives one
LEFT row per probe row. `exactlyOne_of_covered` needs a separate coverage
premise. Decided examples show what non-overlap does not give: a probe in a
gap, before the first start, at an exclusive end, with a `NULL` time, or on an
open-ended row read as never matching matches nothing, and a closed
`[start, end]` join matches the shared boundary of adjacent periods twice.

The model states what a passing check means; it does not prove that the
generated SQL computes it (the Rust tests compare it with a reference model on
the evaluator) or that the Rust diagnosis implements the admission rule.

## Combined research replay (#169, #171, #182)

From this directory, set `$lean` as in Local replay. Compile in dependency
order and import all modules together (PowerShell). This writes compiled
modules to a fresh temporary directory; remove the printed directory after use.

```powershell
$modules = @(
  'Join','Count','BagUnion','FilterPush','GroupUnique','NullTruth','Fanout',
  'SemiJoin','KeyTransfer','GuardedFilter','PremiseClassifier','Replay',
  'NullableAnti','OuterGuard','ClassMean','AsOf'
)
$previous = $env:LEAN_PATH
try {
  $tmp = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString())
  $env:LEAN_PATH = (New-Item -ItemType Directory -Path $tmp -ErrorAction Stop).FullName
  $env:LEAN_PATH
  foreach ($name in $modules) {
    & $lean -j1 -DwarningAsError=true -o "$env:LEAN_PATH/$name.olean" "$name.lean"
    if ($LASTEXITCODE) { throw "Failed: $name" }
  }
  ($modules | ForEach-Object { "import $_" }) -join "`n" | & $lean -j1 -DwarningAsError=true --stdin
  if ($LASTEXITCODE) { throw 'Combined import failed' }
} finally {
  $env:LEAN_PATH = $previous
}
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

## Active-only customer uniqueness (#406)

`ActiveCustomer.lean` models the #401 example:

```sql
SELECT o.* FROM orders AS o
LEFT JOIN customers AS c ON o.customer_id = c.customer_id AND c.is_active
```

with `unique(customers, [customer_id], where is_active, matching sql)`. A
customer has a nullable key and a nullable `is_active`; `ON` and the contract
scope both admit only TRUE. `toParent` maps a customer to a `Join.lean` parent
whose `active` is that truth value.

| Theorem | Statement |
| --- | --- |
| `on_eq_prefilter` | The `ON` conjunct gives `JoinTrial.leftJoin` against `activeParents` |
| `atMostOne` | Scoped SQL uniqueness gives at most one `ON` match per order, NULL included |
| `preserve` | Under that premise, `SELECT o.*` returns the orders unchanged, via `removeLeft` |
| `scopedUnique_iff` | The premise is exactly preservation for every bag of orders |
| `nullSafe_sql`, `global_scoped` | Null-safe or unscoped uniqueness implies it, not conversely |

`activeBound` needs every parent key to be unique, inactive rows included.
`preserve` constrains only active customers. Its fixture repeats customer 1
as inactive and with NULL `is_active`, repeats customer 2 as NULL `is_active`,
and has two active customers with NULL keys. Global and null-safe uniqueness
fail, but projection still holds; `decide` evaluates the same join. Three
counterexamples keep this scoped contract or make the duplicate explicit:

- dropping `AND c.is_active` turns five orders into twelve rows
  (`unfiltered_counterexample`);
- reading NULL `is_active` as active (`IS NOT FALSE`) duplicates order 2
  (`unknown_counterexample`);
- two active rows with one key fan out (`duplicate_active_counterexample`).

`check_lean.py` compiles the module and then replays four mutations from stdin:
an unfiltered `ON`, NULL as active, a contract scope wider than `ON` and an
unscoped contract. Lean must reject each one. Each was rejected inside a
proof or example, not at parsing. Three warm Windows x64 checks of the module
against a prebuilt `Join.olean` took 1.53 to 1.57 s. Its `#print axioms`
reports list only `propext`, `Classical.choice` and `Quot.sound`.

**Theorem coverage is not runtime admission.** These results hold for the
model: nullable natural keys, a nullable Boolean flag and one equality
conjunct. They do not show that a warehouse satisfies the contract, that Rust
recognizes the query shape, filter or contract, or that admission permits the
rewrite. #401 tracks Rust consumption under admission. Its walkthrough test
currently carries a scoped unique contract without converting it into a key.

## Union partitions (#409)

`UnionPartition.lean` stands alone. Rows are lists of nullable naturals by
position, bags are lists, `UNION ALL` is concatenation and `distinct` keeps one
occurrence of each row, comparing `NULL` equal to `NULL`. `agrees` is SQL `=`
(equal and `NULL`-free) or null-safe equality.

| Theorem | Statement |
| --- | --- |
| `unique_append` | A union is unique on a key **iff** each branch is and the branches are disjoint on it |
| `disjoint_widen`, `unique_widen` | Facts on fewer key columns hold on the whole key |
| `disjoint_select`, `unique_select` | Branch facts on the columns selected into output positions hold on those positions |
| `disjoint_sql_of_nullSafe`, `disjoint_nullSafe_of_sql` | Null-safe separation implies SQL separation; the converse needs non-null keys |
| `distinct_eq_self_iff` | `DISTINCT` leaves a bag unchanged iff it has no repeated row |
| `unionAll_eq_distinct` | Null-safe branch keys and null-safe separation on the same key make `UNION ALL` equal `UNION DISTINCT` |
| `partitioned_union` | The same through branch projections, with separation on output positions `ds ⊆ ks` read through each branch's own selection |
| `unionAll_eq_distinct_sql` | The SQL route, with non-null key columns |

The negative fixtures are closed by `decide` and each exhibits the duplicate
`DISTINCT` removes: a duplicate inside one branch (`duplicate_in_branch`),
unseparated unique branches, a separated key column the union drops
(`dropped_key`), a key selected into a different output position
(`crossed_key`), SQL separation with `NULL` keys on both sides, a SQL key with
two `NULL` keys, and non-transitive separation of three branches.
`partition_column` is the positive case: shards unique on `id` and disjoint on
`region`, with ids repeating across shards.

`check_lean.py` also compiles six weakened copies from stdin and requires Lean
to reject each: SQL `=` matching `NULL`, set-semantics uniqueness, a SQL branch
key, SQL separation, separation on a column outside the key, and the right
branch read through the left branch's selection. Each fails inside a proof or
fixture.

These are model results. The Rust union rule in `kumosql-facts`
(`union/unique_disjoint`, `union_all_equivalence`) follows the same premises,
and its tests replay it on every small instance and on random executed plans;
nothing here is generated from or checked against that Rust code. A Lean
theorem is not evidence that a warehouse satisfies the premises: a passing
disjoint-keys check is evidence about the data it ran on.
