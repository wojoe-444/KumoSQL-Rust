# Four pinned grouping replays (#206)

`complete_batch` checks all decoded recordings together in Lean. `batch_iff`
requires a permutation of four independently pinned records and proves
`InputVerified` for every member. Reordering is harmless, but omission,
duplication or replacing one mode with another fails even if every record
passes in isolation. The batch theorem is not a fifth benchmark run. It
does not authenticate the execution log or the surrounding run inventory.

The report decoder rejects duplicate fields and accepts only unsigned integer
number tokens. In particular, Python must not silently convert `-0` to a valid
zero-based column ordinal before checking the claim.

From the repository root, with cached Cargo dependencies, Lean 4.24.0 and Python 3 on PATH:

```sh
python -B experiments/conditional/prometheus/check_groups.py
```

This runs the harness and both checks in sequence. It audits 14 named theorem
reports across three modules before checking the generated batch. The manual
commands below print these module reports but do not enforce their inventory.
The runner overrides inherited
report and module paths, refuses a missing or empty report even if Cargo
exits successfully, and removes temporary evidence on exit. Cargo build
outputs remain in its configured target directory. To retain the evidence
for inspection instead, run the individual steps in a fresh shell:

```sh
set -eu
work=$(mktemp -d)
export KUMOSQL_GROUP_DISTINCT_REPORT="$work/report.json"
cargo test --locked --offline -j1 -p kumosql --test four_mode_harness independent_proof_path_coverage_of_proven_verdicts -- --exact
cd experiments/conditional/prometheus
export LEAN_PATH="$work/modules"
mkdir "$LEAN_PATH"
for mod in Replay GroupRows GroupBinding; do
  lean -j1 -DwarningAsError=true -o "$LEAN_PATH/$mod.olean" "$mod.lean" || exit 1
done
python -B replay_groups.py "$KUMOSQL_GROUP_DISTINCT_REPORT"
python -B -m unittest test_replay_groups
```

The opt-in test report overwrites the named file with synthetic SQL, layouts and
fingerprints. No warehouse, runtime Lean dependency or CI proof step. Use only a
fresh report from a successful run: the adapter cannot authenticate execution.
The adapter pins the SHA-256 of compact JSON for the sorted list of 476
`[origin, id, mode, status]` rows. This detects substitutions even with
unchanged totals. It does not bind unrelated fixture contents. The tests
use the same report environment variable and reject status swaps and
duplicate identities. Recheck every run before changing the pin.

At the 119-case baseline, 57 of 476 runs were proven. The separate experimental
recorder replayed four: smoke_group_by_equals_distinct and dedup-distinct-vs-group-by
in schema and project. These are two SQL pairs, not four distinct laws. The old
#177 recorder still scores zero. Project adds two view layouts; only the referenced
scan layout enters its digest. Python checks the entire expected report, including
those views and each (origin, id, mode), and recomputes SHA-256. Schema and
project share the same certificate per fixture. `RunVerified` additionally checks
origin, fixture ID, mode, status and the full layout digest (SHA-256 of compact
JSON with sorted object keys). `unique_request` proves one accepted identity
cannot represent two different fixture/mode requests. Tests challenge each of
these five fields in all four runs at both layers, including direct Lean checks
with unchanged certificates. Lean checks all 15 certificate fields against
fixed pins and proves projected multiplicities for all finite scan lists, including
duplicate and NULL keys. The tests challenge 60 field substitutions at both layers.
For each substitution the test bypasses the Python report gate and asks Lean
to prove the altered claim cannot satisfy `Verified`. The `verified_iff`
theorem characterizes acceptance for arbitrary claims, not just these mutations.
Replay requires exactly one dependency report per generated theorem. The
tests also audit 109 named controls: 60 claim, 20 identity, 20 input, four wrong-column and
five batch checks. An empty Lean run can exit successfully, so the tests
require these reports independently of the process exit status. Only
`propext`, `Classical.choice` and `Quot.sound` are allowed. The audit parser
depends on Lean 4.24.0 diagnostics and assumes a trusted compiler and imports.

`ColumnLaw` reads the recorded group, before and after ordinals from each claim.
It groups by one slot and projects another from the last representative, then
compares that bag with DISTINCT on the opposite slot, respecting direction.
`columns_iff` proves that universal equality on unrestricted nullable integer
slots holds exactly when all three ordinals agree. Different output slots are
separated by one row; a different grouping slot by two rows with the same
group value but different outputs. Mismatched grouping models a binding error,
not GoogleSQL execution of an invalid query. Constraints tying slots together
could invalidate necessity. Agreement alone cannot catch three identical but
wrong ordinals, so the fixture pins remain necessary. The tests mutate all three
ordinals together in each emitted record and require both Python and Lean to
reject the result.

`InputVerified` checks the literal ordered SQL pair and full layout against
Lean templates, including the two project views in project mode. Lean looks
up the exact table and checks all three recorded positions for `customer_id`
of type `INT64`. Twenty rejection tests vary either query, type, position or
view inventory while holding all digests fixed. Python is still trusted for
JSON decoding and translation to Lean literals. The interpretation of these
exact SQL templates remains manual; Lean checks inputs, not provenance. It does
not verify SQL parsing, lowering, hashing, actual execution in the stated mode,
the harness, or BigQuery itself. Only successful unordered results of valid queries
on the same fixed relation are compared. A volatile view can produce different
inputs across executions even when its name and column layout stay unchanged.
The general Rust API accepts more spellings than the two manually mapped pairs;
none of those other inputs receives independent replay credit here.
