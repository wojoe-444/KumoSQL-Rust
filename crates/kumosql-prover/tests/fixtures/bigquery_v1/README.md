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
| `invalid_side`, `invalid_kind` | For `invalid`: `left`, `right` or `both`, and `syntax` or `analysis`. An analysis error that is raised whether or not the table and column exist (an ungrouped column) is `sql`; one that needs the column types or names is `schema`. |
| `unknown_reason`, `nondeterministic_sides`, `inexact_sides` | Why an `unknown` is unknown. |
| `settling_facts` | Facts that would flip a `different` pair to `equivalent` if a contract declared them. The witness breaks them and every agreement database satisfies them. |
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
  order, `RAND()`, `CURRENT_DATE()`) or floating-point summation order. Any `equivalent` or `different` answer is
  wrong here. A fact that no mode declares does not make a pair `unknown`: facts are never assumed, so a database
  that satisfies everything listed and still splits the bags makes the pair `different`
  (`fanout-undeclared-unique-key-left-join`; `settling_facts` names the key that would flip it).

Runtime errors are out of scope: no case depends on a query failing on some data.

### Realizable databases and the weakest mode

* Witnesses and agreement databases must be databases BigQuery can hold. An `ARRAY` cell is never NULL (a NULL
  array written to a table is stored as an empty array) and has no NULL elements, and the validator rejects both.
* `SUM` and `AVG` over `FLOAT64` are documented as non-deterministic, and a `STRING` key can carry a column
  collation that is coarser than the grouping or join that uses it. An equivalence that rests on exact summation
  or on key equality (a re-grouped `SUM`, a join to a grouped dimension) therefore needs the column types and has
  `weakest_mode` `schema` at the earliest. Pairs that compute the same aggregate over the same rows in the same
  grouping stay `sql`.
* A window `ORDER BY` has no `NULLS FIRST` or `NULLS LAST` modifier in the BigQuery grammar (only the query-level
  `ORDER BY` does), so NULL placement inside `OVER` is written with an `IS NULL` sort key.

## Provenance and review

* Every pair is original and written for this repository on the synthetic `shop`/`analytics` schema. The
  techniques are textbook SQL semantics (outer-join placement, `NOT IN` with NULLs, window frames, calendar
  boundaries, ...). No SQL was imported from a customer, a warehouse or another repository, and no private
  names appear.
* Expected answers are derived by hand from the documented BigQuery semantics before any engine is run.
* The cross-check is the pure-Rust reference evaluator `kumosql-eval` (a dev-dependency of `kumosql-prover`, so the check runs inside this crate and its fixtures stay in the same package), which does not depend on the prover
  (it shares only the SQL parser). It re-computes every bag in the files and checks the facts. Cases it cannot
  run declare why in `reference_check` and are marked hand-only in `review.cross_check`.
* `review.independent_reviewer` is `null` everywhere: a second human reviewer has not yet read the expected
  answers. A reviewer fills it in per case; a changed answer needs a note in the PR that explains the semantics.

## Held-out partition

About a third of the cases are `held_out`. They are kept apart from the development cases so rule work is not tuned to them;
they cover the same families but are not copies of the development pairs. Rule work, debugging and threshold choices use
`development` only. Read `held_out` results as an evaluation: report them separately, and do not edit a
held-out case after seeing an engine's answer for it unless the expected answer is wrong on the merits.
Moving a case between splits needs the same justification. A development case never names a held-out case, in
any field, so reading the development set does not reveal what is held out; the validator checks this.

## Checks

```
cargo test -p kumosql-prover --test bigquery_analyst_fixtures
```

verifies the format, the coverage matrix (a valid pair and a deceptive change in every family, in both
splits), the four modes, every bag and every claimed fact against the reference evaluator, rejection of the
`invalid` cases, and the nondeterminism flags of the `unknown` cases. It is offline and takes under a second.

## Known gaps

* Collation is only covered by one hand-checked case (`fanout-collated-comparison-defeats-binary-grouped-key`)
  because the reference evaluator declines `COLLATE`.
* `EXCEPT ALL` is rejected by the evaluator by name rather than by BigQuery's own analyzer. The documented set-operator
  grammar lists only `UNION ALL`, `UNION DISTINCT`, `INTERSECT DISTINCT` and `EXCEPT DISTINCT`, so `invalid-except-all`
  rests on that grammar (a syntax error), not on a warehouse run.
* No case covers `STRUCT`, `NUMERIC`, `JSON`, time zones other than UTC and Los Angeles, recursive CTEs, or
  runtime errors.

## Reading these files from other harnesses

The four-mode runner (#134) reads the shared fields above and ignores everything else. The extra facts here use
different names than its optional extension fields: this directory has `contracts` (a list of
`{kind, table, columns}`) and `project_models` (`table -> SELECT`), whereas that runner reads `x_contracts`
(`{"not_null": {table: [column]}, "unique_keys": {table: [[column]]}}`) and `x_project_models`. Neither set of names
collides with the other, so both load, but until a loader maps one onto the other the runner scores the cases that
depend on a contract as `unsupported` in `contracts` mode and does not inline project models.
