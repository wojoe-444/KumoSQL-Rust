# Four-mode BigQuery proof harness

An offline Rust integration test measures what the prover decides from BigQuery SQL alone and what each extra kind of input adds. It runs the same pairs four times. Each run sees only what its mode allows.

```sh
cargo test -p kumosql --test four_mode_harness -- --nocapture
```

The test is local and offline: no warehouse, hosted service or telemetry. It writes files only when you set `KUMOSQL_FOUR_MODE_REPORT` (the JSON report path) or `KUMOSQL_FOUR_MODE_FLOOR` (a proposed baseline path). `KUMOSQL_FOUR_MODE_CORPUS` names another directory of case files to load in place of the shared corpus, so a candidate corpus can be scored without copying it into the tree; a directory that is missing or holds a bad file fails the run. The mixed-dialect [prover canary](testing.md#shared-prover-canary) stays a separate regression suite and is not changed.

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
- a project model that cannot be inlined in `project` and `contracts` modes: one that is no single readable query, that neither query reads (a misspelled name would leave its declared table in place as a plain table), or whose output columns differ from the columns the schema declares for it. Name checks stay on in every mode (`compare_names` is never changed), so a pair whose output column names differ is not equivalent.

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

Facts are decoded strictly. Table names are matched by their exact normalized dotted name (case-insensitive, backticks removed), never by suffix. Each of these fails the load, so a defect never turns into a silently weaker or stronger case: a fact that is not an object, has no `kind`, `table` or non-empty `columns`, repeats a column, names a table or column outside `schema`, carries an unknown field or a `null_semantics` other than `equal` or `distinct`; two schema tables, columns or models whose names differ only by case; a model named like the harness's own (`four_mode_case_left`, `four_mode_case_right`); a `format_version` other than 1; a case with `weakest_mode` `contracts` that states no contract.

Keys compare as `GROUP BY` does, NULLs equal, which is how the prover reads a declared key and how the shared corpus defines one. A `unique_key` whose NULLs are `distinct` says less than that, so it is accepted only when every key column is also declared `not_null` in the same case; otherwise the `contracts` mode of the case is `unsupported`.

### Mode verdicts and below-mode witnesses

| Field | Meaning |
|---|---|
| `mode_verdicts` | The shared corpus's verdict of an ideal engine in each of the four modes. Must hold all four modes and agree with `expected` and `weakest_mode`: `unknown` below `weakest_mode`, the expected verdict from it on, `unknown` everywhere for an `unknown` pair; a contradiction fails the load. Without it, an `equivalent` pair is `unknown` below `weakest_mode` and a `different`, `invalid` or `unknown` pair is judged the same in every mode. |
| `below_mode_witness` | `{tables, left_bag, right_bag}` for an `equivalent` pair whose `weakest_mode` is `project` or `contracts`: a database that keeps every fact of the modes below, breaks a fact of `weakest_mode` (a contract, or a model table that is not its definition's output) and on which the bags differ. A test evaluates it: the bags must be the ones recorded, so a witness that keeps the fact it should break fails. |

Other fields of the shared corpus (`agreement_checks`, `tags`, `provenance`, `review`, ...) are ignored here; `cargo test -p kumosql-eval --test bigquery_analyst_fixtures` owns them.

## Verdicts and scoring

Per case and mode the runner records the prover status (`proven`, `not_equivalent`, `unknown`), the reason, proof method, assumptions and where they came from (`sql`, `schema`, `declared_facts`, `modeling`, `suggested_conditions`), conditions, whether a counterexample was independently re-checked, whether the run timed out and its latency. The outcome class is one of:

| Class | Meaning |
|---|---|
| `proved` | Expected `equivalent`, proven, in a mode at or above `weakest_mode`. |
| `refuted` | Expected `different`, `not_equivalent`. A counterexample is re-evaluated on its own; `witness_checked` says whether it held. |
| `conditional` | Unknown, but the prover names facts under which the pair would be equivalent. Never counted as proven. |
| `unknown` | Not decided. The cause is `parse`, `timeout` or `unproven`. |
| `error` | Expected `invalid`, and the prover reported that a side does not parse. |
| `unsupported` | The mode's adapter cannot take the case. |
| `timed_out` | A bounded run was cut short. |
| `refuted_below_weakest` | The ideal answer in this mode is `unknown` although the pair has a known answer (it needs more input), and the prover refuted it with a counterexample this harness re-evaluated. Correct, but not a catch. |
| `wrong` | A verdict the expectation rules out: a proof of a pair expected `different`, `invalid` or `unknown`; a proof in a mode whose ideal answer is not `equivalent` (below `weakest_mode`); a refutation of an `equivalent` pair in a mode where it is decidable; a refutation of an `invalid` or `unknown` pair; a refutation below the mode's ideal answer without a witness that re-evaluates; a counterexample that does not re-check, or that breaks a contract in `contracts` mode. |

Every case is judged against the ideal answer of the mode it ran in (`mode_expected` in the report), not only against the global `expected` and `weakest_mode`. A fixture whose label looks wrong is reported as `wrong` like any other: the runner does not excuse it. Triage separates a fixture defect from a wrong verdict by reading the case.

`wrong` fails the run. So does a case that no longer reaches the outcome recorded for it in the baseline (`floor.json`: case id -> mode -> `proved` or `refuted`), because a protected result was lost.

Identity pairs (the same text on both sides, ignoring case and whitespace) are tagged and left out of the substantive coverage denominator.

## Relation to the verdict contract (#96)

The modes follow the run modes of the verdict contract in #96 (PR #129): `sql` is SQL only, `schema` is names and types, `project` is upstream derived, `contracts` is authorized assumptions. Each record also carries an `analyst_outcome` and a `scope` in that vocabulary:

| Record | `analyst_outcome` |
|---|---|
| `proved` without declared facts | `scoped`, with `scope: successful_results`: the prover lists that runtime errors are not modeled, so the proof is never `unconditional` and never a production-substitution gate |
| `proved` that lists declared facts | `conditional` |
| `conditional` | `conditional`; the suggested facts are hints, never a proof |
| `refuted`, `refuted_below_weakest` | `witnessed_difference` |
| everything else | `unresolved` |

The harness tracks the verdicts as they are today. When #96 changes result fields, adapt `score.rs` only.

## Known limits

- `weakest_mode` and `expected` are the fixture author's reasoning; the runner treats a proof below `weakest_mode` as wrong, so a mislabeled case fails loudly and needs review.
- Most shared-corpus cases state no contract, so `contracts` mode is `unsupported` for them and its denominator is small. Treating a contract-less case as `project` plus nothing would repeat the project column, so it is left unsupported until the corpus owner and the contract loader decide otherwise.
- The `contracts` mode feeds facts straight into `ProverSchema` declared facts. A contract loader or admission policy (#53 and its follow-ups) would replace that adapter when it lands.
- The `project` mode reads upstream models through `kumosql::refactor::pipeline_equivalence` and inlines them. It does not use project lineage beyond that.
- Counterexamples are re-checked with the bounded evaluator (`kumosql::prover::eval`), which does not model windows, `UNNEST`, `LIMIT`, arrays or timestamps. Those witnesses are `unevaluable`, not confirmed, and a witness that holds an array is unevaluable rather than a mismatch. Names compare as case-insensitive here; exact-case checking is a #96 gap.
- Bag equality in the witness check reads a string that spells a plain number as that number, so `"7"` and `7` compare equal.
- Latency is wall-clock on the machine that runs the test. It is reported, never asserted.
