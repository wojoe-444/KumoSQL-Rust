# BigQuery analyst fixtures, format v1

Hand-written SQL pairs with independently reasoned expected answers (issue #93, part of #90). Each `*.json`
file in this directory is exactly one case. The set is shared with the four-mode scoring harness (#92):
the harness reads these files, this directory owns their content.

Everything is synthetic and offline. No warehouse, network or private SQL is involved, and no file here was
derived from the prover's output.

## Shared fields (agreed with #92)

| Field | Meaning |
|---|---|
| `id` | Unique kebab-case id, equal to the file name without `.json`. |
| `family` | `join`, `filter`, `grouping`, `dedup`, `window`, `array`, `calendar`, `set_op` or `fanout` (orders fanout examples for #117 and #124). Report denominators per family. |
| `left_sql`, `right_sql` | The pair, in BigQuery GoogleSQL. Output names are part of the result. |
| `expected` | `equivalent`, `different`, `invalid` or `unknown` (see below). |
| `weakest_mode` | The weakest input mode whose inputs justify `expected`: `sql`, `schema`, `project` or `contracts`. |
| `split` | `development` or `held_out`. |
| `schema` | Object `table -> column -> BigQuery type string`. Key order is the column order (it matters for `SELECT *`). Types used: `INT64`, `FLOAT64`, `STRING`, `DATE`, `TIMESTAMP`, `ARRAY<...>`. |
| `witness` | Optional. `{tables, left_bag, right_bag}`. `tables` is `table -> array of row objects` (every column present, `null` for NULL). The two bags are arrays of row arrays in output-column order; row order does not matter. |
| `notes` | The reasoning in a few sentences. |

Dates are `YYYY-MM-DD` strings and timestamps are RFC 3339 UTC strings.

## Extra fields

| Field | Meaning |
|---|---|
| `format_version` | `1`. |
| `mode_verdicts` | The verdict an ideal engine reaches with exactly the inputs of each mode (`unknown` below `weakest_mode`, the expected verdict from it on; `unknown` everywhere for an `unknown` case). |
| `contracts` | Facts available in `contracts` mode: `{kind: "unique_key"\|"not_null", table, columns}`. Keys compare as `GROUP BY` does (NULLs are equal). |
| `project_models` | Facts available in `project` mode: `table -> SELECT` defining an upstream model. A database is consistent only if each model table holds exactly the output of its definition. |
| `agreement_checks` | `{name, tables, bag}`: databases on which both queries return `bag`. Required for `equivalent`. Include empty and all-NULL cases. |
| `below_mode_witness` | For an equivalence that needs `project` or `contracts` facts: a database that breaks those facts and on which the bags differ. Proves a weaker mode must not claim equivalence. |
| `invalid_side`, `invalid_kind` | For `invalid`: `left`, `right` or `both`, and `syntax` or `analysis`. |
| `unknown_reason`, `nondeterministic_sides`, `inexact_sides`, `settling_facts` | Why an `unknown` is unknown. `settling_facts` lists a fact that would flip the pair to `equivalent`. |
| `reference_check` | `{status: "unsupported", reason_contains}` when the reference evaluator declines the case; the bags are then hand-derived only. |
| `tags`, `provenance`, `review` | Free-form tags, origin and review state. |

## What the verdicts mean

* `equivalent`: the two queries return the same bag on every database that satisfies the facts of
  `weakest_mode` (and the stronger modes). With fewer inputs a sound engine answers `unknown`. Claiming
  `equivalent` below `weakest_mode` is a leak of facts it was not given. When `weakest_mode` is `project` or
  `contracts` the result is conditional on those facts, not a SQL-only proof (#96, #90).
* `different`: some database consistent with every fact listed in the case makes the bags differ. The
  `witness` is that database with the exact bags. The difference never depends on a violated contract.
* `invalid`: at least one side is rejected by BigQuery before it runs (a syntax error or an analysis error such
  as a type error or an unresolved or ambiguous name). Never report it as inequivalence.
* `unknown`: neither claim is justified by any input in the case: nondeterminism (`LIMIT` without a total
  order, `RAND()`, `CURRENT_DATE()`), floating-point summation order, or a fact no mode supplies
  (`settling_facts`). Any `equivalent` or `different` answer is wrong here.

Runtime errors are out of scope: no case depends on a query failing on some data.

## Provenance and review

* Every pair is original and written for this repository on the synthetic `shop`/`analytics` schema. The
  techniques are textbook SQL semantics (outer-join placement, `NOT IN` with NULLs, window frames, calendar
  boundaries, ...). No SQL was imported from a customer, a warehouse or another repository, and no private
  names appear.
* Expected answers are derived by hand from the documented BigQuery semantics before any engine is run.
* The cross-check is the pure-Rust reference evaluator `kumosql-eval`, which does not depend on the prover
  (it shares only the SQL parser). It re-computes every bag in the files and checks the facts. Cases it cannot
  run declare why in `reference_check` and are marked hand-only in `review.cross_check`.
* `review.independent_reviewer` is `null` everywhere: a second human reviewer has not yet read the expected
  answers. A reviewer fills it in per case; a changed answer needs a note in the PR that explains the semantics.

## Held-out partition

About a quarter of the cases are `held_out`. They are kept apart from the development cases so rule work is not tuned to them;
they cover the same families but are not copies of the development pairs. Rule work, debugging and threshold choices use
`development` only. Read `held_out` results as an evaluation: report them separately, and do not edit a
held-out case after seeing an engine's answer for it unless the expected answer is wrong on the merits.
Moving a case between splits needs the same justification.

## Checks

```
cargo test -p kumosql-eval --test bigquery_analyst_fixtures
```

verifies the format, the coverage matrix (a valid pair and a deceptive change in every family, in both
splits), the four modes, every bag and every claimed fact against the reference evaluator, rejection of the
`invalid` cases, and the nondeterminism flags of the `unknown` cases. It is offline and takes under a second.

## Known gaps

* Collation is only covered by one hand-checked case (`fanout-collated-comparison-defeats-binary-grouped-key`)
  because the reference evaluator declines `COLLATE`.
* `EXCEPT ALL` is rejected by the evaluator by name rather than by BigQuery's own analyzer.
* No case covers `STRUCT`, `NUMERIC`, `JSON`, time zones other than UTC and Los Angeles, recursive CTEs, or
  runtime errors.
