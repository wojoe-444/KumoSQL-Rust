# Discovering missing NULL assumptions (#216)

Given fixed guarded dependencies and visible and hidden grouping slots,
which row NULL profiles can we allow without invalidating the rewrite?
`WeakestPolicy.lean` searches over arbitrary Boolean policies on presence
flags, not SQL expressions. A weaker assumption allows more profiles.

`safe_iff` connects safety to bag agreement for all legal inputs via #215.
Safety passes to subsets of allowed profiles (`downward`). Consequently
`envelope`, the union of all individually safe profiles, contains every
safe policy. A weakest safe policy must allow this entire union because
it must include each safe singleton. Run `conflict` on the union:

- `none`: the union is safe and is the weakest assumption (`synthesis`).
- `some pair`: the rows have distinct, individually safe profiles that no
  safe policy can admit together (`obstruction`). No weakest policy exists.

For the #214 guard on `v` requiring `v` to determine `h`, the search admits
exactly `00`, `10`, `11` in `(v,h)` order and finds no conflict. It recovers
`h IS NULL OR v IS NOT NULL` without being given that formula.

In contrast, suppose all non-null values of one hidden slot must agree
and no slots are visible. NULL-only and non-null-only are safe separately.
Allowing both admits `[NULL,0]`, yielding one visible group but two refined
groups. This uses mathematical grouping by the empty tuple, not SQL global
aggregate semantics. The search does not rank incomparable alternatives.

Follow `NULL_PROFILES.md` to build the imports, then run
`lean -j1 -DwarningAsError=true WeakestPolicy.lean` with the same `LEAN_PATH`.
Eight controls and three axiom audits run. This small-width reference
implementation in `WeakestPolicy.lean` may repeat a full five-state search for each candidate row
profile. It does not infer that an actual database satisfies a policy.

`PolicyGraph.lean` evaluates the rules once per canonical pair for a fixed
request. It stores failing pairs in enumeration order. A policy is unsafe
exactly when it admits both endpoints of an edge. Only self-loops matter
when checking one profile, so `candidate` uses just those edges. `reuse`
and `exact_witness` preserve the first concrete witness, not just the
verdict. The list still has exponential worst-case size and a lookup may
scan every loop. This is not a polynomial-time algorithm.

For a clean offline replay run `python -B replay_policies.py` with Lean
4.24 on PATH. It builds seven modules in a temporary directory and checks
30 named axiom reports. Python independently enumerates two-row tables
over NULL, 0 and 1 (wire sentinel -1 for NULL) and compares distinct
group counts. It checks all 16 policies and every visible/hidden subset
pair for each system of up to two of the 16 nontrivial single-output
guarded rules on two columns. It searches for a greatest policy directly
by inclusion, without assuming the singleton criterion. All 35,072 safety
decisions and 395 obstruction pairs must match, with no missing or repeated
requests. Five altered records must fail. This bounded test checks the
implementation, not the general theorem or SQL lowering.
