# Darwin: moving a left join across UNION ALL

Start with a probe bag of `(nullable integer key, payload)` rows. Write `I(R)`
and `L(R)` for inner and left joins of that probe to `R` on ordinary SQL
key equality, projecting only the probe payload. Write `+` for UNION ALL,
`*` for an inner equijoin projecting the left key, and `<=` for **set**
inclusion of non-null keys. All inputs refer to one snapshot.

The top two search results, in order, were:

```text
A <= B, B <= A    : I(A)   + L(B)   = I(B)   + L(A)
A <= C, B <= A    : I(A+B) + L(A*C) = I(A*C) + L(A+B)
```

Neither law needs uniqueness, non-null keys, or equal fanout. For example,
at a probe key with 2 A rows, 5 B rows and 3 C rows, the second law gives
7 + 6 copies on one side and 6 + 7 on the other. The interesting part is
absence: the left join contributes one extra copy **only** when its inner
join is empty. The inclusions make the two absences coincide, even though
one branch adds fanouts and the other multiplies them. NULL probes always
get that one extra copy. These are discoveries within this grammar, not
claims of historical novelty.

## Replay

From this directory, with Python 3.10+ and a trusted Lean 4.24.0 binary:

```powershell
$lean = "$env:TEMP/kumo-lean-6cc5ed6838/lean-4.24.0-windows/bin/lean.exe"
python -B -m unittest -v
python -B run.py --lean $lean
python -B run.py --lean $lean --emit
```

The default stdout is JSON with complete synthetic witnesses, including
payload-to-multiplicity pairs. `--emit` instead writes the self-contained
checked Lean source to stdout as UTF-8. Both modes regenerate everything,
including the negative checks. No network, warehouse, installation or
persisted lemma cache. Each Lean invocation uses stdin and a fresh temporary
working directory and `LEAN_PATH`, removed on exit. `-B` avoids Python cache
files. A failed check, timeout, or incomplete audit stops the run.

## What was learned

1. `search.py` enumerates one or two branches, allowing repetition, from
   `{inner, outer, semi, anti} × {A, B}`. It compares unordered pairs of
   plans without shared branches. It materializes matches on lists and
   compares **payload multisets**, not just cardinalities.
2. For each falsified equation, the miner looks for one or two base facts
   excluding every observed counterexample. The vocabulary follows the SQL
   matching variant of [Layer 1 facts](../../../docs/facts.md): uniqueness
   ignores NULLs and inclusion never requires a parent for a NULL. Only
   subset-minimal training covers survive; each branch must vary. Rank by
   distinct branches, distinct relation operators, summed branch variation,
   admitted worlds, then fewer facts. Enumeration breaks ties. No target
   equation is supplied. A finite survivor is a conjecture only.
3. `proof.py` translates the winner to arbitrary natural hit counts, then
   lifts pointwise equality to the projected bag of **every** probe list
   and all right bags. Only after Lean accepts the seed and its axiom
   report does `run.py` admit it for expansion. A failed winner stops this
   bounded experiment; the other candidates are not certified.
4. Substitute two distinct binary relations over A, B, C into the learned
   equation (ordered choices from three sums and three products). Discard
   its old guards and mine fresh base assertions. The child proof applies
   the checked `seed` at the new counts and proves its premises using
   positivity of products and `omega`. The whole proof is checked again
   from source. The reusable asset is the learned scalar theorem, not a
   table of test successes or a claim of unbounded autonomous learning.

## Observed controls

On Python 3.12 and Lean 4.24.0 (797c613), four unit tests passed. Generation
one generated 658 equations, falsified 655, skipped three unfalsified ones,
and retained 17 candidate/guard pairs after filtering. Generation two
generated and falsified 30 equations and retained 66 candidate/guard pairs
(including symmetries and alternative guards). **Only the two winners were
proved.** The UTF-8/LF SHA-256 of the emitted source was
`ac1ac29787c157a0a375f941866999438a0149ca8666612bfeba5ddae92a4ccc`.

- **Ablation:** the empty library generates zero children. More importantly,
  give the identical child goal and guards to the seed's direct strategy
  before declaring the seed: unfolding and `omega` leave it **unknown**.
  Reuse succeeds. This is a strategy comparison, not impossibility of a
  different direct proof.
- **Holdout:** training uses 0–2 copies of key 0 per table, plus NULLs.
  Holdout uses 0/1/3/5 copies of -7, independently 0/2 copies of 83, two
  NULLs, repeated probe rows, an orphan and payload collisions. No holdout
  feeds search or ranking. The winners admitted 5/9 and 15/27 training
  worlds, then 20/64 and 160/512 holdouts, with no disagreements. Both
  have concrete nonempty, unequal-fanout witnesses in the JSON.
- **Mutation:** capping the first seed branch at two copies per probe passes
  all admitted training worlds but fails holdout (payload 0: 8 vs 10).
  Deleting each of the four premises separately also has a concrete
  counterexample satisfying the remaining premise. The five mutated scalar
  proofs and ablation must fail at exactly their intended arithmetic tactic
  lines. Failed tactics alone do not establish falsehood. A unit test also
  exhibits equal totals hiding different payload bags.

## Trust boundary

`Model.lean` defines probe-major traversal: for each probe occurrence,
inner, left, semi and anti produce respectively `n`, `max 1 n`, `min 1 n`
and `1 - n` copies (natural subtraction), and UNION ALL adds copies. List
equality in this traversal implies bag equality; no SQL ordering is claimed.
The append and pair hit-count laws are proved from lists. The emitted file
audits all eight theorems with `#print axioms`; only `propext`, `Quot.sound`
and `Classical.choice` were used. Warnings are fatal. Trust Lean and its
standard environment, the model and the mapping from the displayed plans
to the emitted statements. The Python interpreter and translation are not
formally verified. The JSON is a run report, not a trusted proof object.

No SQL parser, evidence admission, freshness tracking, errors, residual
filters, composite keys or arbitrary join chains. The coordinator's separate
filtered orders/customer/tags case is **unsupported**, not a discovery or a
negative verdict. No warehouse fact is inferred from synthetic examples.
