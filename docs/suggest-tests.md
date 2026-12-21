# Suggesting checks to unlock refactors

`kumosql suggest-tests` answers one offline question: **which read-only BigQuery checks would make the most conditional refactors proved?**

```sh
kumosql suggest-tests PROJECT_DIR --schema schema.json
kumosql plan-refactor PROJECT_DIR --keep auto --schema schema.json --suggest-tests
```

The command returns a `kumosql/suggest-tests/v1` document (`kumosql schema suggest-tests`). `plan-refactor --suggest-tests` attaches the same body (without `schema`, `kumosql_version`, and `source`) as `suggested_tests`, computed on the original project in the time left under the run's `--max-seconds` deadline.

## Guarantees

- **Offline only.** KumoSQL never runs a warehouse query, never contacts BigQuery, and never writes a file.
- **Read-only SQL.** Every emitted `check_sql` passes `kumosql_sql::validate_generated_readonly_query`. Zero violations (or no returned rows for assertion queries) means the check passes.
- **Never admitted into a proof.** A discovered stand-in candidate is a hypothesis only (`evidence.hypothesis: true`). Its draft description warns that it is unverified. To use a confirmed stand-in in a proof or refactor, run its `check_sql` in your own BigQuery project first, save `draft_contract.document` to a file, and pass it back with `--stand-ins` and `--admit data`.
- **Identifiers only.** Output names tables, columns, and model keys; it never embeds raw warehouse data rows or model SQL bodies.

## Recommendation kinds

| Kind | What it checks | Draft contract |
| --- | --- | --- |
| `stand_in_candidate` | Two root tables hold the same rows (discovered from names, rare shared columns, and modulo-swap twin readers, or a supplied contract refused for want of a passing check) | `kumosql/stand-in/v1` document + Dataform assertion (when keys are known) |
| `uniqueness_check` | A key column set is unique in a table | Dataform assertion |
| `not_null_check` | A column is never `NULL` (or never `NaN`) | Dataform assertion |
| `fd_check` | A functional dependency holds in a table | `kumosql/fd-contract/v1` document + Dataform assertion |
| `scope_check` | A foreign key holds, or another opaque premise with prover-supplied check SQL | Dataform assertion (for foreign keys) |

## Scoring

Identical premises across producers (near-duplicate model merges, near-duplicate supersets, shared-model extractions, folds, and stand-in contracts) are merged under a typed dedup key so one shared check ranks above checks that unblock only one target.

For a recommendation `r` and each candidate target `t` it blocks:

- `credit(r, t)` is `1` when `r` is the sole premise blocking `t`, or `1 / k` when `t` needs `k` distinct premises.
- `impact(r)` sums `credit(r, t) * (weight(t) + 0.5 * log2(1 + downstream_models) + 0.5 * log2(1 + consumer_reads) + cost_share)`.
- `effort(r)` is `1 + 0.25 * (tables_scanned - 1)` plus a log-scaled term for scanned bytes when `--stats` is given.
- `score(r)` is `impact(r) * confidence(r) / effort(r)`.

Flags and missing inputs appear under `prerequisites` and do not divide credit. Premises without generated SQL appear under `unverifiable` and are never ranked.

## Time budgets and partial results

Pass `--max-seconds N` to cap the wall-clock runtime. Every prover call clamps to the remaining budget and collectors stop at unit boundaries. When the budget expires, the document sets `partial: true`, adds a note, and reports lower-bound unlock counts covering what was collected.

## Extra checks with `--schema`

When `--schema` is supplied, the API layer enriches the top shown recommendations with:

- `key_check_sql` for `uniqueness_check` recommendations;
- `reconcile_sql` and key checks for `stand_in_candidate` recommendations that have keys.

Without `--schema`, `extra_checks` is empty and `check_sql` is still returned.

## Surfaces

- **CLI:** `kumosql suggest-tests PROJECT_DIR [flags]` and `kumosql plan-refactor --suggest-tests [--suggest-tests-top N]`.
- **Library:** `kumosql_api::suggest_tests` and `kumosql_refactor::test_advice` (with `kumosql_analysis::stand_in_discovery` and `kumosql_contracts::premise_assertion`).
- **MCP:** `suggest_tests` (`open_world: false`).
- **Python:** `kumosql.suggest_tests(...)` and `kumosql.plan_refactor(..., suggest_tests=True, suggest_tests_top=...)`.

See also [Project refactoring](refactor.md) and [Standalone contracts and the prover](contracts.md).
