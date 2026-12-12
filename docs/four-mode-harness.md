# Four-mode BigQuery proof harness

An offline Rust integration test measures what the prover decides from BigQuery SQL alone and what each extra kind of input adds. It runs the same pairs four times. Each run sees only what its mode allows.

```sh
cargo test -p kumosql --test four_mode_harness -- --nocapture
```

The test is local and offline: no warehouse, hosted service or telemetry. It writes files only when you set `KUMOSQL_FOUR_MODE_REPORT` (the JSON report path) or `KUMOSQL_FOUR_MODE_FLOOR` (a proposed baseline path). `KUMOSQL_FOUR_MODE_CORPUS` names another directory of case files to load in place of the shared corpus, so a candidate corpus can be scored without copying it into the tree; a directory that is missing or holds a bad file fails the run. The mixed-dialect [prover canary](testing.md#shared-prover-canary) runs separately. It checks that GoogleSQL refuses bare Calcite `EXCEPT` before testing the equivalent `EXCEPT DISTINCT` spelling against the original proof floors.

## Input modes

Modes accumulate: each one adds inputs to the one before it.

| Mode | Prover input | Adapter |
|---|---|---|
| `sql` | The two queries. No schema at all. | `kumosql::prover::prove_equivalent` with `schema: None` |
| `schema` | Plus table and column names and types. No NOT NULL, key or foreign-key facts. | `ProverSchema` built from the case's `schema` |
| `project` | Plus assertion-free project definitions: the schema as declared project sources, and any upstream models the case lists, inlined into both sides. No assertions, keys or NOT NULL. | `kumosql::refactor::pipeline_equivalence` (`Pipeline::from_queries`, `inlined`, `prover_schema`) |
| `contracts` | Plus explicit contract facts (NOT NULL, unique keys, foreign keys) the case declares. | `ProverSchema` declared facts on top of the project schema |

A mode that cannot take a case is recorded as `unsupported`, never skipped and never counted as a pass. That covers:

- a case without contract facts in `contracts` mode (it would only repeat `project`);
- a case whose contracts include a fact the adapter cannot express exactly: a kind other than `unique_key` and `not_null`, or a key whose NULLs are distinct on columns not declared NOT NULL. The whole `contracts` mode is unsupported then, and none of the case's facts reach another mode;
- a project model that cannot be inlined in `project` and `contracts` modes: one that is no single readable query, that neither query reads (a misspelled name would leave its declared table in place as a plain table), or whose output columns differ from the columns the schema declares for it. Name checks stay on in every mode (`compare_names` is never changed), so a pair whose output column names differ is not equivalent;
- a case whose SQL uses table names the prover cannot tell apart though BigQuery can, in every mode: two spellings of one table that differ only by case (`Shop.Orders` and `shop.orders`; the prover folds names to lower case and BigQuery does not), or an unqualified name that fits two declared tables (`orders` against `a.orders` and `b.orders`). A verdict about such a case would answer a different question than the SQL asks.

## Case files

One case per `*.json` file. Files whose names start with `_` are ignored. Every other `*.json` file must hold one case: an unreadable file fails the run, so a bad fixture is never silently dropped. Fields beyond those below are ignored.

```json
{
  "id": "join_orders_customers_filter_pushdown",
  "family": "joins",
  "left_sql": "SELECT ...",
  "right_sql": "SELECT ...",
  "expected": "equivalent",
  "weakest_mode": "schema",
  "split": "development",
  "schema": { "orders": { "order_id": "INT64", "customer_id": "INT64" } },
  "witness": {
    "tables": { "orders": [ { "order_id": 1, "customer_id": 7 } ] },
    "left_bag": [ [1] ],
    "right_bag": [ [1], [1] ]
  },
  "notes": "How the expected answer was reasoned."
}
```

| Field | Type | Meaning |
|---|---|---|
| `id` | string | Unique across all loaded corpora. Letters, digits, `_`, `-`, `.`. |
| `family` | string | Operator family; the denominator group of the summary. |
| `left_sql`, `right_sql` | string | The pair, as BigQuery SQL. |
| `expected` | `equivalent`, `different`, `invalid`, `unknown` | Independently reasoned truth. `invalid`: at least one side is not valid BigQuery. `unknown`: not decidable from the inputs; the prover must claim neither proof nor refutation. |
| `weakest_mode` | `sql`, `schema`, `project`, `contracts` | The weakest mode known to suffice for the expected answer. |
| `split` | `development`, `held_out` | Held-out cases are summarized separately and never tuned against. |
| `schema` | object | Table -> column -> BigQuery type string. Lower-cased on read. May be `{}`. |
| `witness` | object, optional | `tables`: table -> rows, each row an object column -> JSON value. `left_bag`, `right_bag`: result rows as arrays, in output-column order. Dates are `YYYY-MM-DD` strings; `NUMERIC` values are strings or numbers. |
| `notes` | string | Provenance and the reasoning for the expected answer. |

How a witness is used: the loader checks that the two bags differ for `different` cases and agree for `equivalent` ones. A separate test evaluates both queries on `witness.tables` with the bounded evaluator and requires the bags to match, or records that the evaluator does not support the query.

A witness database is built strictly, and a defect fails the test instead of being repaired: a row must have a value for every column of its table (write `null` for a NULL; a missing cell is never read as NULL), a value must fit the declared type (`INT64` takes an integer, `STRING` a string, `BOOL` a boolean, `DATE` a valid `YYYY-MM-DD` string, `FLOAT64` a number or `"NaN"`, `"Infinity"`, `"-Infinity"`, `NUMERIC` a number or decimal string; `7` is not the text `"7"`), two tables whose names fold to one key are an error rather than one silently replacing the other, and a row may not repeat a column under another case. A type the evaluator has no value for (`TIMESTAMP`, `BYTES`, arrays, structs) is unevaluable, not a mismatch.

### Facts: two spellings

Contract facts and upstream models have two spellings. Both decode to the same facts. A case uses one spelling per kind of fact: stating contracts in both `contracts` and `x_contracts`, or models in both `project_models` and `x_project_models`, fails the load (which one wins would be a guess; an empty value counts as stating it).

| Field | Spelling | Meaning |
|---|---|---|
| `contracts` | canonical, shared corpus (#93) | Array of `{"kind": "unique_key" or "not_null", "table": "shop.customers", "columns": ["customer_id"]}`. An optional `null_semantics` of `equal` (the default) or `distinct` may be added to a `unique_key`. |
| `x_contracts` | harness smoke set | `{"not_null": {"t": ["c"]}, "unique_keys": {"t": [["a", "b"]]}, "foreign_keys": {"t": [{"columns": ["c"], "parent": "p", "parent_columns": ["k"]}]}}`. |
| `project_models` | canonical | `{"analytics.dim": "SELECT ..."}`. The table the model defines is normally also listed in `schema`, so the lower modes see it as a plain table. |
| `x_project_models` | harness smoke set | The same map; the model's table need not be in `schema`. |

Where the facts are visible:

| Fact | `sql` | `schema` | `project` | `contracts` |
|---|---|---|---|---|
| contracts (either spelling) | no | no | no | yes |
| project models (either spelling) | no | no | yes, inlined into both queries | yes, inlined |

Facts are decoded strictly. Table names are matched by their exact normalized dotted name (case-insensitive, backticks removed), never by suffix. Each of these fails the load, so a defect never turns into a silently weaker or stronger case: a fact that is not an object, has no `kind`, `table` or non-empty `columns`, repeats a column, names a table or column outside `schema`, carries an unknown field or a `null_semantics` other than `equal` or `distinct`; a foreign key whose columns and parent columns have different types (`INT` and `INT64` are one type, `INT64` and `STRING` are not); two schema tables, columns or models whose names differ only by case; a model named like the harness's own (`four_mode_case_left`, `four_mode_case_right`); a `format_version` other than 1; a case with `weakest_mode` `contracts` that states no contract; an empty entry of `x_discharged_assumptions`.

`x_discharged_assumptions` (harness field, optional) lists exact texts of prover assumptions the case treats as discharged. A discharged assumption is an authorized premise: a proof that lists it is `conditional` with `authorized_assumptions` evidence, never an assertion-free proof. Nothing is discharged automatically, and the match is exact, case included.

Keys compare as `GROUP BY` does, NULLs equal, which is how the prover reads a declared key and how the shared corpus defines one. A `unique_key` whose NULLs are `distinct` says less than that, so it is accepted only when every key column is also declared `not_null` in the same case; otherwise the `contracts` mode of the case is `unsupported`.

### Mode verdicts and below-mode witnesses

| Field | Meaning |
|---|---|
| `mode_verdicts` | The shared corpus's verdict of an ideal engine in each of the four modes. Must hold all four modes and agree with `expected` and `weakest_mode`: `unknown` below `weakest_mode`, the expected verdict from it on, `unknown` everywhere for an `unknown` pair; a contradiction fails the load. Without it, an `equivalent` pair is `unknown` below `weakest_mode` and a `different`, `invalid` or `unknown` pair is judged the same in every mode. |
| `below_mode_witness` | `{tables, left_bag, right_bag}` for an `equivalent` pair whose `weakest_mode` is `project` or `contracts`: a database that keeps every fact of the modes below, breaks a fact of `weakest_mode` (a contract, or a model table that is not its definition's output) and on which the bags differ. A test evaluates it: the bags must be the ones recorded, so a witness that keeps the fact it should break fails. |

Other fields of the shared corpus (`agreement_checks`, `tags`, `provenance`, `review`, ...) are ignored here; `cargo test -p kumosql-eval --test bigquery_analyst_fixtures` owns them.

## Verdicts and scoring

Per case and mode the runner records the prover status (`proven`, `not_equivalent`, `unknown`), the reason, proof method, assumptions and where they came from (`schema`, `scope`, `declared_facts`, `discharged`, `external`, `unknown`, plus `no_declared_facts` and `suggested_conditions`), conditions, how the refutation was independently checked, whether the run timed out and its latency. The raw outcome class is one of:

| Class | Meaning |
|---|---|
| `proved` | Expected `equivalent`, proven, in a mode at or above `weakest_mode`. |
| `refuted` | Expected `different`, `not_equivalent`. A counterexample is re-evaluated on its own; `witness_checked` says whether it held. |
| `conditional` | Unknown, but the prover names facts under which the pair would be equivalent. Never counted as proven. |
| `unknown` | Not decided. The cause is `parse`, `timeout` or `unproven`. |
| `error` | Expected `invalid`, and the prover reported a parse error, a non-query, or a column missing from a declared table. Without a schema an unresolved implicit output name remains unknown. |
| `unsupported` | The mode's adapter cannot take the case. |
| `timed_out` | A bounded run was cut short. |
| `refuted_below_weakest` | The ideal answer in this mode is `unknown` although the pair has a known answer (it needs more input), and the prover refuted it with a counterexample this harness re-evaluated. Correct, but not a catch. |
| `wrong` | A verdict the expectation rules out: a proof of a pair expected `different`, `invalid` or `unknown`; a proof in a mode whose ideal answer is not `equivalent` (below `weakest_mode`); a refutation of an `equivalent` pair in a mode where it is decidable; a refutation of an `invalid` or `unknown` pair; a refutation below the mode's ideal answer without a witness that re-evaluates; a counterexample that does not re-check, or that breaks a contract in `contracts` mode. |

Every case is judged against the ideal answer of the mode it ran in (`mode_expected` in the report), not only against the global `expected` and `weakest_mode`. A fixture whose label looks wrong is reported as `wrong` like any other: the runner does not excuse it. Triage separates a fixture defect from a wrong verdict by reading the case.

`wrong` fails the run. So does a case that no longer reaches the outcome recorded for it in the legacy raw floor (`four_mode_floor.json`: case id -> mode -> `proved` or `refuted`), because a protected result was lost.

Identity pairs (the same text on both sides up to whitespace outside quotes) are tagged and left out of the substantive coverage denominator. Case counts: a name or string literal that differs only by case (`'A'` against `'a'`, `Name` against `name`, `AS X` against `AS x`) makes a different query, and so does whitespace inside a literal. A pair that differs only in keyword case is therefore counted as substantive; this errs toward counting, never toward hiding.

### Evidence mode, scope and outcome

Three things are recorded apart, so none stands in for another.

| Field | Question | Values |
|---|---|---|
| `evidence_mode` | Which inputs did the answer really use? | `sql_only`, `names_and_types`, `upstream_derived`, `authorized_assumptions`; `null` when the mode could not take the case |
| `scope` | What does the theorem quantify over? | `successful_results` when a proof lists that runtime errors are not modeled, else `none` |
| `analyst_outcome` | What does it guarantee? | `scoped`, `conditional`, `witnessed_difference`, `unresolved` (never `unconditional`) |

`evidence_mode` is not the mode the run was given. It starts from the run's inputs (names and types supplied; a project model actually inlined; the declared-facts premise consumed) and then follows the rule *a mode adds inputs, so a result a weaker mode of the same case already reached did not need them*: it keeps the weaker mode's evidence, and `inherited_from` names that mode. A proof that `schema` mode reaches is `names_and_types` in `project` and `contracts` too, even though those runs inline a model or list the declared-facts note, so an inherited schema-only proof is never reported as `upstream_derived` or `authorized_assumptions`. A `project` run that inlines no model has no upstream evidence at all. A proof only `contracts` reaches, listing declared facts, is `authorized_assumptions`.

Assumptions are classified by exact text, never by words they contain:

| Class | Texts | Effect on a proof |
|---|---|---|
| `schema` | `T has exactly its declared columns (declared)`, `a and b have the same T type (declared)` | none: names and types the caller supplied |
| `scope` | the runtime-errors assumption | sets `scope: successful_results` |
| `declared_facts` | the declared-facts note, `T.c is NOT NULL (declared)` | authorized premise: conditional |
| `discharged` | an assumption the case lists in `x_discharged_assumptions` | authorized premise: conditional |
| `external` | NaN, tie breaking, user-defined routines, exact arithmetic and its operand, order and fixed-point variants, `USING` and qualified-name resolution | open premise: conditional |
| `unknown` | any other text | open premise: conditional |

### Credit

The raw outcome stays what the prover answered, judged against the case. `credit` is the stricter reading the credited metrics count:

| `credit` | Meaning |
|---|---|
| `credited` | A proof whose only premise beyond supplied names and types is the errors scope (`analyst_outcome: scoped`), or a refutation whose witness this harness checked itself. |
| `conditional` | A raw proof that rests on a declared or discharged premise, an open premise (`open_assumptions`), a missing errors scope, or output labels that differ only by case (the prover compares names lower-cased and an unaliased name may not be the case the table declares). `analyst_outcome: conditional`. It is never counted as assertion-free. |
| `unchecked` | A raw refutation whose witness is unevaluable or unsupported. It is reported apart and is not a `witnessed_difference`. |
| `not_credited` | Everything else. |

A proof of a pair whose output shapes provably differ (another arity, or names that differ beyond case) is `wrong` whatever the prover says.

### How a refutation is checked

* With a counterexample the harness builds the database itself and evaluates both queries on it. It never fills anything in: a missing cell is not NULL, a cell of the wrong kind for its declared type (a string in an `INT64` column; an integer fits `FLOAT64` and `NUMERIC`) fails the counterexample, two tables whose names fold to one key fail it, and in `contracts` mode a broken contract fails it. A contract the database cannot be shown to keep (a table name that fits two tables, a missing key or parent column, a short row) is `unsupported`, never kept. A foreign key whose parent table is absent is broken as soon as a child row has a non-NULL key. Output names compare exactly, case included. A cell of a type the evaluator has no value for (`TIMESTAMP`) is `unsupported`.
* Without a counterexample (`structural`) the harness reads the text of the two queries. It confirms the refutation when the output arity differs or the output names differ beyond case, or when both queries read no table and evaluate to different results. Closed queries that agree make the refutation `failed`. Otherwise nothing independent supports it and the check is `unsupported`.

`witness_check` is one of `none`, `confirmed`, `structural` (both checked), `failed` (the run is `wrong`), `unevaluable` and `unsupported` (reported separately, never counted as checked). `refuted_below_weakest` still needs a `confirmed` witness.

### Baselines and migration

Two baselines guard the two readings, and a ledger ties them together:

| File | Protects |
|---|---|
| `four_mode_floor.json` | The legacy raw floor: what the prover answered. Unchanged by the scoring review; it is never edited to match the credited floor. |
| `four_mode_credited_floor.json` | The credited floor: pairs that earn `credited` as `proved` or `refuted`. |
| `four_mode_credit_migration.json` | The ledger: every raw-floor pair that is not credited, with the reason. |

The run fails when a raw pair is lost (`LOST`), when a credited pair loses its credit (`LOST-CREDIT`), and when the three files disagree: a raw pair in neither the credited floor nor the ledger (`UNLEDGERED`), in both (`AMBIGUOUS`), credited at another class (`MISMATCH`), a credited pair the raw floor does not protect (`CREDITED-NOT-RAW`), a ledger line for a pair the raw floor does not protect (`STALE`), or a ledger line for a pair that is credited now (`PROMOTE`). A demotion is therefore a reviewed line in the ledger with its reason, and never a silent loss or a quietly lower bar.

To regenerate after a deliberate change, run the test with `KUMOSQL_FOUR_MODE_CREDITED_FLOOR=<path>` and `KUMOSQL_FOUR_MODE_MIGRATION=<path>` (and `KUMOSQL_FOUR_MODE_FLOOR=<path>` for the raw floor), review the difference, and copy the files into `crates/kumosql/tests/fixtures/`. Nothing is written unless a variable is set.

### Report migration

`KUMOSQL_FOUR_MODE_REPORT` now writes `kumosql-four-mode-report-2`. Fields of version 1 keep their meaning, except that `witness_check` gains `unsupported` (the former `structural` is `structural` only when the text confirms it) and `assumption_sources` uses the vocabulary above (`scope`, `external`, `unknown`, `discharged` replace `modeling` and `other`). New fields: `evidence_mode`, `inherited_from`, `credit`, `credit_reason`, `open_assumptions`, `output_labels`, `witness_detail`. The text summary keeps the raw table and adds a `raw (legacy floor)` line, a `credited` line (assertion-free proofs, checked refutations, proofs left conditional, refutations unchecked split into not evaluable and unsupported) and the evidence modes of the raw proofs.

## Relation to the verdict contract (#96)

The modes follow the run modes of the verdict contract in #96 (`docs/equivalence-contract.md`): `sql` is SQL only, `schema` is names and types, `project` is upstream derived, `contracts` is authorized assumptions. The contract says to record the run mode separately from the facts actually used, which is what `evidence_mode` does. Each record also carries a `scope` and an `analyst_outcome` in that vocabulary:

| Record | `analyst_outcome` |
|---|---|
| `proved`, `credit: credited` | `scoped`, with `scope: successful_results`: the errors scope is the only premise beyond supplied names and types. Never `unconditional`, and never a production-substitution gate |
| `proved`, any other credit | `conditional`: it rests on declared or discharged premises, an open assumption, or a scope the prover did not state |
| `conditional` | `conditional`; the suggested facts are hints, never a proof |
| `refuted`, `refuted_below_weakest` with a checked witness | `witnessed_difference` |
| a refutation whose witness is unevaluable or unsupported, and everything else | `unresolved` |

The harness tracks the verdicts as they are today. When #96 changes result fields, adapt `score.rs` and `evidence.rs` only.

## Independent proof-path coverage (#177)

Research only. This measures how much of what the prover proves on this benchmark has a proof path outside the prover's own search. It changes no verdict, report field, floor or dependency. It never runs or requires Lean.

```sh
cargo test -p kumosql --test four_mode_harness coverage -- --nocapture
```

**The benchmark, fail-closed.** `independent_proof_path_coverage_of_proven_verdicts` measures the fixed benchmark only: the smoke set and `crates/kumosql-prover/tests/fixtures/bigquery_v1`. It looks up both directories by their fixed paths, not through `corpus_dir`, which silently drops a missing corpus. The run fails before measuring if any of these holds:

- `KUMOSQL_FOUR_MODE_CORPUS` is set.
- The loaded case ids of an origin differ from the committed inventory, `crates/kumosql/tests/fixtures/certificate_coverage_inventory.json`: 32 smoke and 87 `bigquery_v1` ids, generated from the tracked case files at `1179644`. The inventory is pinned apart from the directories, so a case file deleted from disk is still expected, whether or not any floor protects it. A case the inventory does not list, or one from an origin it does not know, fails too. Regenerate the inventory only as a reviewed change when cases are added or removed on purpose.
- Either directory is missing or empty.
- The set of file stems for either origin differs from the loaded case IDs. This checks membership, not the association of each ID with its file: swapping two files’ contents can preserve both sets.
- A case the raw floor (`four_mode_floor.json`) protects is missing.

A missing or partial corpus therefore cannot shrink the denominator. `the_coverage_baseline_fails_closed_on_a_missing_or_incomplete_benchmark` checks each of these conditions. One part of that test removes an unprotected case of each origin with no directory check at all, which is what a file deleted from disk looks like once the listing and the loader agree. The inventory alone must report exactly that case as missing.

**What is counted.** The denominator is every `proven` run, in every mode. Each proven run gets the same SQL, schema and options the prover saw, and the test tries `kumosql::prover::certificate::record` on it. `record` only rewrites the more complex query into the simpler one, so the test tries left to right first, then right to left, and reports the direction. It then calls `certificate::replay` on whatever was recorded. Each proven run lands in exactly one class:

| Class | Meaning |
|---|---|
| `rust_replayed` | Rust recorded an exact v1 certificate for the same inputs and replayed it |
| `rust_replay_failed` | Rust recorded a certificate it cannot replay on the same inputs. This fails the run |
| `gap_no_schema` | `sql` mode has no schema, and `record` requires one |
| `gap_outside_certificate_scope` | Neither direction is covered by the v1 rules and the narrow SQL shape they accept. The two rules are dropping a weaker INT64 `>` conjunct and removing an unused LEFT join to a grouped key |

The test also tries `record` on every run that is not proven. A certificate recorded there goes in `recorded_outside_denominator` and is never credited. **Every** recording must replay on the inputs it came from, proven or not, and an unproven recording must be for a pair expected `equivalent`. Otherwise the run fails (`Coverage::problems`). `coverage_problems_catch_unreplayable_or_unsafe_recordings` checks that an unproven recording that does not replay, one for a `different` pair, a proven recording that does not replay and an empty denominator are each reported.

Set `KUMOSQL_CERTIFICATE_COVERAGE_REPORT=<path>` to write the JSON (`kumosql-certificate-coverage-1`). It holds counts by mode, family and harness credit. Only recordings for proven runs include the full certificate, synthetic SQL and layout. Unproven recordings are reported separately without those inputs. Nothing is written unless the variable is set.

**Independent Lean replay.** Lean credit needs two things: the #171 adapter (`experiments/lean-joins`) binds a certificate Rust recorded for a benchmark case, *and* Lean checks that same certificate. The Rust test never does either. It reports only the bound it can prove: Lean cannot replay a certificate that does not exist, so Lean-replayed runs are at most the runs Rust recorded. The two #171 fixtures are not benchmark cases. Replaying them is not coverage, and an adapter that *could* replay a case has not replayed it.

**Controls.** `certificate_coverage_controls_are_live` runs six synthetic control cases through the same suite and `measure` (24 runs). None of them is part of the benchmark.

| Control | Required |
|---|---|
| `control_grouped_left`, `control_weaker_filter` (the #171 pairs, the filter one written simpler side first) | In `schema` and `project` mode, each records in the direction its rule allows and replays, whether or not the pair is proven. The certificate equals, as a parsed JSON value, the committed fixture that the Lean trial reads. The bytes are not compared (whitespace, key layout and line endings can differ). The Lean adapter decodes the JSON; it does not hash the file. It does not replay on swapped or foreign SQL |
| `control_grouped_left_qualified` (the same pair over `shop.orders` and `shop.dim`, declared under those names) | Records and replays. Its certificate differs from the unqualified one and does not replay on the unqualified SQL or schema; the reverse also fails |
| `control_qualified_sql_unqualified_schema` (`shop.orders` in SQL, `orders` declared) | The harness accepts the case and the prover proves it, which suggests it matched the table by name suffix. It is still `gap_outside_certificate_scope`, because certificates look names up exactly. Called directly, `record` refuses qualified SQL against unqualified declarations, and the reverse |
| `control_outside_scope` (`k > 10` against `10 < k`) | Proven, and a gap |
| `control_stronger_filter_dropped` (expected `different`) | Neither proven nor certified |
| Every `sql`-mode proof | `gap_no_schema` |
| Mismatched options on the plain grouped certificate | Replay fails with names off, ordered rows, extended syntax, same tie breaking or no schema |
| Mismatched schema on the plain grouped certificate | Replay fails with a STRING `orders.k` or `dim.k`, reordered `orders` columns, or no `dim`. A table the queries do not read is not bound, so adding one leaves replay unchanged |

Control counts, identical at `15aa16d` and `1179644`: 24 runs, 9 proven (3 distinct cases). Of those, 2 recorded and replayed (`control_weaker_filter` in `schema` and `project`), 3 are no-schema gaps and 4 are out-of-scope gaps. Four certificates were recorded outside the denominator, all replaying and all for equivalent pairs: `control_grouped_left` and `control_grouped_left_qualified`, each in `schema` and `project`.

**Dated observation: the grouped LEFT join control.** On 2026-12-11, at `a1dd04e`, `15aa16d` and `1179644` (`origin/main`), the prover answers `unknown` for the grouped LEFT join controls in `schema` and `project` mode. Rust nevertheless records a v1 certificate for them and replays it. The certificate rules therefore cover a pair the prover's search does not prove, and that certificate earns no coverage credit, because coverage counts proven verdicts only. This describes those commits, not a guarantee. The controls accept either outcome, so a prover that later proves the pair moves it into the denominator instead of failing the test.

### Baseline observed (Windows x64, 2026-12-11)

Measured at `a1dd04e`, `15aa16d` and `1179644` (`origin/main`), with identical results.

| | Runs |
|---|---|
| All runs (119 cases × 4 modes: 32 smoke, 87 `bigquery_v1`) | 476 |
| Proven: the denominator (24 distinct cases, 0 identity pairs) | 57 (42 `credited`, 15 `conditional`) |
| Rust certificate recorded and replayed | **0** |
| Gap: no schema | 16 |
| Gap: outside certificate scope | 41 |
| Certificates recorded outside the denominator | 0 |
| Independent Lean replay | **0** (bounded above by 0 Rust certificates) |

| Mode | Proven | No schema | Outside scope | Recorded |
|---|---|---|---|---|
| `sql` | 16 | 16 | 0 | 0 |
| `schema` | 17 | 0 | 17 | 0 |
| `project` | 18 | 0 | 18 | 0 |
| `contracts` | 6 | 0 | 6 | 0 |

Proven runs by family, with no-schema and out-of-scope gaps in that order (nothing recorded in any family): calendar 3 (1, 2), dedup 4 (1, 3), deduplication 4 (1, 3), fanout 1 (0, 1), filter 6 (2, 4), filters 10 (3, 7), grouping 5 (1, 4), join 9 (3, 6), joins 3 (1, 2), project 1 (0, 1), projection 2 (0, 2), set_op 3 (1, 2), sets 3 (1, 2), windows 3 (1, 2). The family names are reported as each corpus spells them: the smoke set and `bigquery_v1` use different names for some of the same families.

The Lean figure is exact: no benchmark certificate exists, so Lean has nothing to check. The controls show that the zero comes from the narrow v1 rules, not from a broken path. In a separate local run at `a1dd04e`, the #171 Lean trial (`replay_trial.py --check`, Lean 4.24.0) accepted the two fixture certificates in about 8 s. The controls reproduce those certificates as equal JSON values, not byte for byte. That run only shows the Lean path is live. It is not benchmark coverage.

### Trusted boundaries

- **Shared comparison table.** The denominator, the per-mode classes and the safety check on unproven recordings all read the harness's own table: the cases' hand-written `expected` and `weakest_mode` labels, and the `status` the harness records for each run. This measurement trusts that table and does not derive it again. A mislabelled `equivalent` case would let an unproven recording pass the safety check. The harness's existing witness checks and `bigquery_analyst_fixtures` own those labels.
- **Comparison options.** The certificate's `Comparison` premise binds only `compare_names` and `ignore_row_order`. Recording and replay refuse extended syntax and same tie breaking. They ignore the time limit and search settings.
- **The fixture files.** The committed fixture files are shared by the Rust controls and the Lean trial. The Rust control compares JSON values (`main.rs`, the `assert_eq!` on `serde_json::to_value(cert)` against the parsed fixture), not file bytes. They tie the two paths together only for those two inputs.
- **Shared comparison semantics: `crate::comparison::compare`.** The certificate's `AtMostOneMatch` step reaches `grouped_join_bound` and its `compatible` check in `crates/kumosql-prover/src/plan/bound.rs` (line 24 at `1179644`). That check calls `crate::comparison::compare(Int64, Int64, Int64, SqlEquality)` and requires `at_most_one_group`. The prover's canonical join rules call the same function, in `crates/kumosql-prover/src/canonical/join_rules.rs` (line 426), and read `at_most_one_group` and `coverage_compatible` from it. A wrong entry in that comparison table could therefore make the prover and the certificate path agree on the same wrong grouped-join bound. Rust certificate replay is not independent of it. Only the Lean model, which defines SQL equality and grouping itself, is independent of that table.
- **Rust certificate path.** It shares the `kumosql_sql` tokenizer, parser and AST with the prover. It lowers queries through its own `plan` module, which the prover's equivalence search does not use. It uses no rule search, sampling, SMT, oracle or declared keys. Its replay checks a claim again in Rust; it is not an independent checker. It binds the layouts of the tables the queries read, looked up by exact name, and nothing else in the schema.
- **Lean replay.** It would add the #171 Python adapter (binding, hashing, the narrow grammar) and the typed Lean model. It would trust neither Rust's verdict nor the GoogleSQL semantics or errors beyond that model (see `experiments/lean-joins/REPLAY.md`).
- A replayed certificate states equal bags where both queries succeed. It does not authorize substitution.

## Known limits

- `weakest_mode` and `expected` are the fixture author's reasoning; the runner treats a proof below `weakest_mode` as wrong, so a mislabeled case fails loudly and needs review. Credit never relabels a fixture or hides a wrong answer: a `wrong` record fails the run whatever its credit.
- Most shared-corpus cases state no contract, so `contracts` mode is `unsupported` for them and its denominator is small. Treating a contract-less case as `project` plus nothing would repeat the project column, so it is left unsupported until the corpus owner and the contract loader decide otherwise.
- The `contracts` mode feeds facts straight into `ProverSchema` declared facts. A contract loader or admission policy (#53 and its follow-ups) would replace that adapter when it lands.
- The `project` mode reads upstream models through `kumosql::refactor::pipeline_equivalence` and inlines them. It does not use project lineage beyond that. Whether a proof really depended on an inlined model is decided only by comparison with the weaker modes of the same case, not by reading the proof.
- No assumption is discharged automatically. NaN, tie, routine and arithmetic hypotheses keep a proof conditional until a case lists the exact text in `x_discharged_assumptions`, and even then the proof is conditional on an authorized premise, not assertion-free. Discharging one from the types (for example, no `FLOAT64` column is read) would need a type-aware check this harness does not make.
- Counterexamples are re-checked with the bounded evaluator (`kumosql::prover::eval`), which does not model windows, `UNNEST`, `LIMIT`, arrays or timestamps. Those witnesses are `unevaluable` or `unsupported`, never checked, and a witness that holds an array is unevaluable rather than a mismatch.
- DATE granularity. The evaluator holds `DATE` as whole days, and the witness cells accept only `DATE` values for a `DATE` column. A difference that lives below a day (`TIMESTAMP` or `DATETIME` time of day, time zones, `DATE` against `TIMESTAMP` truncation) cannot be witnessed here: a `TIMESTAMP` cell is `unsupported`, and such a refutation stays `unchecked`. A `DATE` difference confirmed on whole days says nothing about the same pair over timestamps, so the calendar cases measure day boundaries only.
- Exact output labels cannot be fully certified. The prover compares names lower-cased, and an unaliased column takes the case its table declares, which the text does not show. The harness confirms a shape difference only beyond case, and a proof whose written labels differ only by case is `conditional`. The re-check of a counterexample compares output names exactly, which the prover does not.
- A name written without an alias is read as written. A pair whose labels cannot be read from the text (`*`, an unnamed expression, a side that does not parse) is neither confirmed nor demoted on labels.
- Table names are folded to lower case by the prover and its evaluator. A case that uses two spellings of one table is `unsupported` rather than scored, so the harness cannot measure how the prover treats BigQuery's case-sensitive table names.
- Bag equality in the witness check reads a string that spells a plain number as that number, so `"7"` and `7` compare equal.
- Latency is wall-clock on the machine that runs the test. It is reported, never asserted.
