# Nullable row joins and Darwin's two bag identities

This optional offline experiment connects [JoinTrial](../lean-joins/) and
[Darwin](../conditional/darwin/) without changing either. It proves statements
about finite lists, not parsed queries or a running database.

## What the proofs say

`Rows.lean` takes arbitrary probe and parent types with key extractors into
`Option K` for a type with decidable equality. `eq3` returns UNKNOWN for either
NULL operand, even two NULLs. `select` uses JoinTrial's `Truth` and `holds`:
only TRUE survives. For **each occurrence** of a probe, INNER emits the full
probe paired with `some parent` for each matching occurrence. LEFT emits those
same rows or a singleton `(probe, none)` when there are no matches (`padded_iff`).
The tag is not a nullable field: a present parent with a NULL payload remains
present. Projection maps a list, and UNION ALL appends lists, without deduplication.

`TrialBridge.lean` specializes equality to nullable naturals. `trial_matches`
uses the imported `JoinTrial.NullTruth.hits_eq_filter`. For arbitrary probe
rows, `trial_inner` and `trial_left` forget only the extra probe fields and
recover **list equality** with `JoinTrial.innerJoin` and `JoinTrial.leftJoin`
on the probe keys. This preserves the actual optional `Parent`, including its
`active` flag. No active-parent filter is implicit.

`DarwinBridge.lean` uses signed `Int` keys and arbitrary, possibly different
payload types. `branches probes X Y` evaluates two joins independently, projects
the probe payload from each, then appends the results. Write `I(X)` and `L(Y)`
for those projected bags, `+` for UNION ALL and `A*C` for a materialized inner
equijoin keyed by the A row. `X <= Y` means every **non-null** key witnessed by
a row of X is also witnessed by a row of Y. All references use the same inputs.

```text
seed_rows   A <= B, B <= A  : I(A)   + L(B)   ~ I(B)   + L(A)
child_rows  A <= C, B <= A  : I(A+B) + L(A*C) ~ I(A*C) + L(A+B)
```

Here `~` is `List.Perm` of payloads, not equality of lengths or preservation of
parent observations. There is no payload equality requirement, uniqueness
assumption, non-null constraint, or fanout bound. The row evaluator uses no
Darwin counts to produce the joins.

* `match_count` identifies the length of the selected rows with Darwin's `hits`.
  `hit_support` and `inclusion` prove that the row guards are equivalent to
  Darwin's `Included`; a NULL probe has zero hits in every table.
* `sumRows` tags payloads by branch; `productRows` retains both sides of each
  real match. `keys_sum` and `keys_product` identify their exact key lists with
  append and Darwin's `pairs`. `sum_support` and `product_support` give union
  and intersection of supports. `child_support` shows both inclusions between
  these inputs: B contributes no new key outside A, and every A key matches C.
* `darwin_inner` and `darwin_left` derive the projected copy counts from rows.
  `interleave` and `branch_perm` permute branch-major append into Darwin's
  probe-major traversal. The final proofs rewrite with the **generated**
  `seedBag` and `childBag`, respectively, then reverse the permutation.
  `Controls.order_matters` exhibits unequal list orders even under equal support.

## Replay and checks

From this directory, with Python 3.10+ and a trusted Lean 4.24.0 distribution:

```powershell
$lean = "$env:TEMP/kumo-lean-6cc5ed6838/lean-4.24.0-windows/bin/lean.exe"
python -ISB replay.py --lean $lean
```

The script copies only source files into a new temporary directory. It runs
Darwin's actual `run.discover` (including seed admission, expansion, holdouts,
ablation and negative checks), wrapping `proof.invoke` in memory solely to add
`-j1`. It requires the UTF-8/LF emission SHA-256 from Darwin's README,
`ac1ac29787c157a0a375f941866999438a0149ca8666612bfeba5ddae92a4ccc`.
This emission **includes** the upstream `Model.lean`; compiling it as `Darwin`
avoids duplicate declarations. The runner builds `Join`, `NullTruth`, `Darwin`,
the row modules and controls from source, with `-j1 -DwarningAsError=true`,
private `LEAN_PATH`, no `LEAN_SRC_PATH` and temporary working directories.
The script prints reports to stdout and removes scratch sources and `.olean`
files on exit. No package manager, network, warehouse, SQL or user data needed.

The runner checks `#print axioms` for every top-level `theorem` in the current
seven modules, including upstream results. The only permitted dependencies are
`propext`, `Classical.choice` and `Quot.sound`; both winners use all three.
It rejects missing, duplicate and unexpected reports. The source scan is a
guard for the present declaration style, not a parser or a security sandbox.

`Controls.lean` first proves concrete results by kernel reduction. A second
run mutates only these checks in memory: wrap each nullable key in `some` so
NULLs match, replace LEFT by INNER, and truncate two identical input rows to
one before a two-match product. Four more checks try to assert bag equality
on counterexamples to dropping each inclusion separately. The remaining guard
is proved in each case. The runner requires seven `decide` failures proving
the mutated propositions false at the expected lines, not just a failed build.
The examples use synthetic rows at key -7 and NULL.

## Trust boundary

Trust the local Lean binary, standard environment, compilation and imported
module loading, the source checkout, Python and the replay machinery. Lean
checks proofs against the emitted definitions and statements; it does not
verify the search, generator, hash check, audit script or correspondence to
intended SQL. The hash detects emission drift, not malicious code. SQL equality,
padding, projections, key-only product observations and the common snapshot are
manual interpretations. No SQL parsing, dialect validation (Meridian #193),
schema coercion, errors, ordering guarantee, warehouse evidence, freshness or
production rewrite authorization follows. There is no Rust or CI dependency.
