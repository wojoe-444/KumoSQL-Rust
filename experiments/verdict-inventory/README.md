# Successful equivalence verdict paths (#179)

This development inventory follows public equivalence successes in `kumosql-prover`. The [repository proof inventory](../proof-coverage/README.md) runs it in CI and links the routes to open semantic obligations. See the [generated report](../proof-coverage/PROGRESS.md) for current totals and [inventory.json](inventory.json) for the audit baseline, evidence gaps, helper pins, risk boundaries and exclusions.

## Run locally

With Python 3.10 or later from the repository root, run

```sh
python3 -ISB experiments/verdict-inventory/check_inventory.py
python3 -ISB experiments/verdict-inventory/check_inventory.py --dump
python3 -ISB experiments/verdict-inventory/check_inventory.py --dump-routes
python3 -ISB experiments/verdict-inventory/test_check_inventory.py
```

The first command exits with zero for a match, one for drift and two for an unreadable input. The dumps print occurrences and current route digests. Controls use disposable copies of the sources.

## Review units

- An **occurrence** identifies verdict vocabulary by file, enclosing item, source text and token. Following text can distinguish identical lines. Every occurrence must be classified. Predicate-level `Decision::Holds` has a separate count.
- A **route function** is a pinned item including its signature, or a whole file marked `*`. SHA-256 covers the text after removing comments and collapsing whitespace. This catches changes to inputs and gates even when a success line stays identical. The repository inventory also fingerprints full source files.
- A **path** describes a public route to success. VP-01 follows dynamic SQLX identity. VP-02 covers closed evaluation. VP-03 and VP-04 cover canonical and predicate proofs. VP-05 through VP-07 cover statement wrappers, identity and script composition. VP-08 and VP-09 cover external backends.
- An **obligation** states a semantic claim that a path depends on. The path level includes inherited obligations. Partial credit requires a theorem or lemma and an explicit gap. Every obligation must name a Lean model, so `absent` fails the check. An `exact` label needs a structured `source-projection` binding, and CI refuses prose. The binding names the translator command that `check_admission.py` uses to regenerate the Lean projection from current Rust, the pinned route functions and the cited statements over that projection. It binds every hypothesis of those statements as an input, a claim, or a premise on a named trusted primitive. Exact means the statement is the obligation over the translated source. It still trusts the translator, the listed primitives and compilation, and it is not an implementation proof.

## Trust and limits

The earlier audit caught new functional dependency and row-condition stages without new terminal verdicts. The present audit follows SQLX input pairing, keyed tie checks, fallback handling and script routine matching. It also records authorization and containment uses of verdict vocabulary separately. All listed helper roots now have pins.

Parser fidelity, AST equality, SQLX compilation and printer behavior remain assumptions. Statement wrappers now check written columns, the determinism of identical statements, fact-free view proofs and the facts earlier statements may break (`statement_premises.rs`); identical statements in a dynamic SQLX file record the masked-expression compilation premise. Review the scanners those checks rely on and external solver encodings. See each path's high-risk boundaries for scope. Certificate replay has separate obligations in the repository inventory and does not authorize a public verdict here.

This scanner uses text and indentation. It skips inline test modules and checks how external test modules are reached. It refuses ambiguous paths, unsupported includes and uncertain layouts. It can miss new vocabulary, macro-generated successes or semantic changes outside its pinned items. Text checks cannot establish equivalence, rule soundness or runtime reachability.

## Maintenance

Review each problem and the affected routes before updating the ledger.

- **UNCLASSIFIED**: a new or changed line. Classify it and add it to a path or an exclusion.
- **STALE**: the line moved, changed or was removed.
- **expected N, found M**: a duplicated line.
- **ROUTE CHANGED**: re-read the listed paths, update the obligations if needed, then pin the new digest (`--dump-routes` prints it).
- **EXCLUDED SPELLING**: a new or removed `Decision::Holds`. Confirm it stays below the verdict level, then update `expected_count`.
- **TEST SCOPE changed**: a file became, or stopped being, test-only. Confirm the declarations and update `scan.test_only_files`.
- **anchor**, **Lean** or **audit** problems: the cited text, theorem or row changed.

Update `baseline.commit` when re-reading the inventory. Then follow the [coverage change protocol](../proof-coverage/README.md#change-protocol).
