# Upstream regression intake

Other SQL engines fix wrong results every release. Many of those fixes turn down a rewrite that looks safe and is not, which is the kind of change KumoSQL proves or refutes. This guide is a manual contributor workflow. You review one upstream over a pinned revision range, record a decision for every candidate you shortlist, and keep each accepted regression as an offline pair that replays on every test run.

Only the review itself uses the network, and you run it yourself. Builds, tests and CI never fetch anything. There is no scheduled job or service, and no caller SQL is sent anywhere.

```sh
cargo test --offline -j 2 -p kumosql --test upstream_intake -- --nocapture
```

The test validates every record, looks for duplicates of each pair in the existing tests, keeps held-out cases out, and replays every accepted case. It writes nothing.

## Sources and cadence

| Upstream | Repository | Licence | What to read | Last reviewed |
| --- | --- | --- | --- | --- |
| DuckDB | [duckdb/duckdb](https://github.com/duckdb/duckdb) | MIT | Patch-release fixes to the optimizer and binder | `v2.0.0..v2.0.1` (`d54cbbe..8d78114`), 2026-12-12 |
| DataFusion | [apache/datafusion](https://github.com/apache/datafusion) | Apache-2.0 | Optimizer, decorrelation and window planning fixes | `cb50961..c61fb09` on `main` (first parent, in 56.0.0), 2026-12-12 |
| GoogleSQL | [google/googlesql](https://github.com/google/googlesql) | Apache-2.0 | New or changed compliance tests | `d82db99`, the [fixture pin](../crates/kumosql-googlesql-fixtures/README.md). Later commits are not yet reviewed |
| SQLGlot | [tobymao/sqlglot](https://github.com/tobymao/sqlglot) | MIT | BigQuery dialect, optimizer, scope, type and lineage fixes | `v30.35.0..v30.40.0` (`324cdef..dae69ec`), 2026-12-12 |
| Calcite | [apache/calcite](https://github.com/apache/calcite) | Apache-2.0 | `RelOptRule` soundness fixes (CALCITE JIRA) | Not yet reviewed |
| SQLancer | [sqlancer/sqlancer](https://github.com/sqlancer/sqlancer) | MIT | Oracles and the bug classes they report | Not yet reviewed. The techniques are in [ternary partition testing](ternary-partition-testing.md) |
| SQLSolver, VeriEQL | Research artifacts | Per artifact | Counterexamples to proof rules | Review when proof rules change |

Review an upstream once per upstream release, and before a KumoSQL release when the last window is more than one upstream release old. Review SQLSolver and VeriEQL when a change adds or widens a proof rule. Each pass is one record with one range, and the next pass starts where the last one ended. A range that is too large to read by hand can be cut to a contiguous sub-range. Record the cut, as the DataFusion pilot does.

## Selecting candidates

Shortlist a fix when its user-visible defect is a wrong query result, a wrong refusal or an unsafe rewrite that a BigQuery query of the same shape could also hit. Skip storage, file formats, memory, spilling, concurrency, client APIs, configuration and CI without further record. The record keeps the screening command and the shortlist rule, so the skipped commits are reproducible from the range.

Prefer fixes that come with a minimal reproduction and an upstream test. Without one, the intended result has to be derived from BigQuery's documented semantics. If it cannot be derived, the candidate is `unresolved`.

## Manual refresh

Use any scratch directory outside the repository. A blobless, tree-less fetch of the range is enough to read commit messages. Read the pull requests in a browser or with `gh`.

```sh
git init --bare duckdb.git && cd duckdb.git
git remote add origin https://github.com/duckdb/duckdb.git
git fetch --filter=tree:0 --shallow-exclude=v2.0.0 origin refs/tags/v2.0.1:refs/tags/v2.0.1
git rev-list --count v2.0.1                     # commits in the range
git log --format='%h %s' v2.0.1 | grep -iE '...'   # the screening pattern from the record
```

Take full 40-digit commits for both ends from `git rev-parse` or `git ls-remote`, never from a branch name. When a range follows `main`, add `--first-parent` to both commands and set `first_parent` in the record. Delete the scratch clone when the record is written. Nothing from it enters the repository except what the record states.

## Records

Records live in `crates/kumosql/tests/fixtures/upstream_intake/`:

* `reviews/<upstream>-<from>-<to>.json`: one review (`kumosql-upstream-review-1`).
* `cases/<id>.json`: one accepted pair in the shared [v1 case format](../crates/kumosql-prover/tests/fixtures/bigquery_v1/README.md), with an `x_upstream` block.

Unknown fields are refused in both, so a misspelt field fails the test.

### Review

| Field | Meaning |
| --- | --- |
| `upstream`, `repository`, `license` | Lower-case name, `https` URL and SPDX licence of the upstream |
| `reviewed_on` | `YYYY-MM-DD` |
| `range` | `from_ref`, `from_commit`, `to_ref`, `to_commit` (full commits), `first_parent`, and `commits`, the count of commits in the range |
| `selection` | `command`, the exact local command that lists the screened commits; `screened`, the number it prints; `shortlist_rule` |
| `candidates` | One entry per shortlisted fix (below) |
| `follow_ups` | `{candidate, proposal, issue}`. `issue` stays `null` until a maintainer files one |
| `summary` | `shortlisted`, `accepted`, `excluded`. These must match the candidates |

A candidate has an `id` (`<upstream>-<issue number>`, or the pull request number when there is no issue), `title`, the fix `commit`, the `issue` and `fix` URLs, a `classification`, a `decision` and a `reason`. An accepted candidate names its `case`. An excluded candidate names its `exclusion`. Use `covered_by` to point to a focused offline test. Give the repository-relative path to a Rust file under a crate's `tests/` directory. The loader checks the existing scan for that path and the candidate ID in the file. It never opens a path supplied by `covered_by`.

| `classification` | Meaning |
| --- | --- |
| `kumosql_defect` | KumoSQL gets the pair wrong too. Accept it and file a KumoSQL issue |
| `upstream_defect` | Upstream was wrong and BigQuery semantics give a clear answer |
| `dialect_difference` | The upstream behaviour is correct for its dialect and differs in BigQuery |
| `unsupported` | KumoSQL cannot yet express the input or the observation |
| `unresolved` | The intended result could not be established. Never accepted |

| `exclusion` | Meaning |
| --- | --- |
| `duplicate` | An existing test holds the pair. Record `duplicate_of` (a file path) and the minimized `probe` pair. The test checks that the file holds the probe |
| `no_bigquery_equivalent` | No BigQuery spelling. With a `probe`, the test checks that KumoSQL's GoogleSQL parser refuses it |
| `outside_scope` | Physical execution, statistics, crashes or runtime errors that a result-level pair cannot observe |
| `unsupported` | Testable once KumoSQL can express it. Add a follow-up |
| `exposure` | Accepting it would reveal a held-out case, or its licence forbids the copy it needs |
| `unresolved` | As above |
| `not_a_pair` | The fix shows in parse acceptance, printing, name resolution, lineage, inferred types or an analysis error, not in two valid queries with different results. Requires `covered_by` |

### Accepted case

The case is a pair in the shared v1 format with `split: development`, a `witness`, `provenance` and `review`. Write it on the synthetic `shop` schema and reason out the expected answer by hand from BigQuery semantics before you run any engine. Then add:

| `x_upstream` field | Meaning |
| --- | --- |
| `upstream`, `repository`, `license` | As in the review |
| `status` | `original` (upstream text unmodified), `adapted` (upstream text modified) or `independent` (written from the description, nothing copied). Equal to `provenance.source` |
| `attribution` | Who reported and fixed it, under which licence |
| `issue`, `fix`, `fix_commit` | As in the candidate |
| `versions` | `affected` and `fixed` upstream versions |
| `dialect` | The upstream dialect and how the case maps it to BigQuery |
| `classification` | As in the candidate |
| `preconditions` | Facts the difference needs, such as NULLs, ties, keys or types |
| `expected_observation` | What each side returns on the witness, and what upstream returned |
| `evidence` | The upstream test or reproduction, and the local cross-checks |
| `owner_suite` | The suite that keeps the case |
| `related` | Development case ids that test a nearby technique |
| `observed_at`, `observed` | The KumoSQL commit and the four-mode outcome class in each mode at that commit |

### Licence and copying

Upstream SQL is copied only when it is unmodified or lightly adapted, the licence is MIT, Apache-2.0, BSD-2-Clause, BSD-3-Clause or ISC, and the attribution names the source. The test refuses `original` or `adapted` under any other licence. Copying whole upstream files follows the [GoogleSQL sample](../crates/kumosql-googlesql-fixtures/README.md): ship the licence and a `NOTICE`. Most engine reproductions use another dialect and another schema, so the usual status is `independent`. Keep the reference and write the pair yourself on the synthetic schema. Never add private SQL, customer names or data.

## Minimize, deduplicate and protect held-out cases

* **Minimize.** Keep one table if one is enough, the fewest columns and the smallest witness that separates the sides. Both sides must stay valid BigQuery. Prefer a witness whose bags do not depend on row order.
* **Deduplicate.** The test lower-cases each side, collapses whitespace and drops backticks, then searches every test and fixture file under `crates/` (`.rs`, `.json`, `.sql`, `.sqlx`, `.test`, `.slt`, `.tsv`, `.yaml`). An accepted pair found in another file fails the run. So does a pair repeated within intake, either way round. Renamed tables and aliases are not caught, so search for the technique as well. A near miss that tests another trigger may be accepted, with the nearby case under `related`.
* **Protect held-out cases.** An accepted case must not repeat a side of a held-out four-mode case (smoke set or `bigquery_v1`), and must not name a held-out case in `related` or `notes`. The failure message does not print the held-out id. Do not open held-out cases while you write a regression. A candidate taken from a GoogleSQL compliance file in a held-out split is `exposure`, unless the scorer records the look as tuned on test, as described in [splits and exposure](../crates/kumosql-googlesql-fixtures/README.md#splits-and-exposure).

## Replay

```sh
# every accepted case
cargo test --offline -j 2 -p kumosql --test upstream_intake replay -- --nocapture
# one case by id
KUMOSQL_UPSTREAM_CASE=duckdb-27811-row-number-offset-filter \
  cargo test --offline -j 2 -p kumosql --test upstream_intake replay -- --nocapture
# a draft directory with reviews/ and cases/, outside the tree
KUMOSQL_UPSTREAM_INTAKE_DIR=/path/to/draft \
  cargo test --offline -j 2 -p kumosql --test upstream_intake -- --nocapture
```

Replay reuses the [four-mode harness](four-mode-harness.md) modules unchanged. It loads the case with the harness's strict loader. It then requires `kumosql-eval`, which shares no rule with the prover, to return the recorded bags on the witness. The prover's bounded evaluator must agree when it can run the queries. When it cannot, for example with window functions, the run says so and never counts the witness as confirmed by it. Last, it scores the pair in all four modes with the public prover. A `wrong` verdict fails the run. So does the loss of a recorded `proved`, `refuted` or `error`. Any other change is printed so that you can review it and update `observed`. Intake cases are not added to the four-mode inventory, floors or certificate baseline.

## Pilot, 2026-12-12

| | DuckDB | DataFusion |
| --- | --- | --- |
| Range | `v2.0.0..v2.0.1`, 1,167 commits | `cb50961..c61fb09` first parent, 87 commits |
| Screened subjects | 44 | 24 |
| Shortlisted | 4 | 4 |
| Accepted | `duckdb-27811`: a filter on `ROW_NUMBER() + 10` is not a top-n filter | `datafusion-26720`: NULL sort keys are peers, so the default `RANGE` frame is not `ROWS` |
| Excluded | `duckdb-28617` (`outside_scope`: a runtime error from cast pushdown), `duckdb-27714` (`outside_scope`: planner statistics), `duckdb-28351` (`unresolved`: an internal error) | `datafusion-24960` (`duplicate` of `crates/kumosql-prover/tests/rules.rs`), `datafusion-25258` (`no_bigquery_equivalent`: `> ANY (subquery)`), `datafusion-23819` (`unsupported`: a unique key whose NULLs are distinct) |
| KumoSQL at `321cb9b` | `kumosql-eval` confirms the witness. The prover answers `unknown` in all four modes, including contracts mode with a declared NOT NULL key | `kumosql-eval` confirms the witness. The prover answers `unknown` in three modes, and contracts mode is `unsupported` because the key's NULLs are distinct |
| Follow-ups | One proposal: a window-aware counterexample search, so the prover can refute the pair. Not filed | Two proposals: refute window pairs with NULL peers, and score key-based simplifications under a unique key whose NULLs are distinct. Not filed |

The evaluator confirms both witnesses. The prover leaves both pairs unresolved. These examples can guide the existing work on [window semantics](https://github.com/wojoe-444/KumoSQL-Rust/issues/110) and [benchmark input modes](https://github.com/wojoe-444/KumoSQL-Rust/issues/92). Both pairs fail the run if a future rule proves them equal. No pilot record copies upstream text.

## SQLGlot sample, 2026-12-12

The record is `reviews/sqlglot-v30.35.0-v30.40.0.json`: 171 commits, 52 screened subjects, 15 shortlisted fixes.

* **Accepted pairs.** `sqlglot-9349`: `5 >= q AND q < 5` is `q < 5`, not `q <= 5`. `sqlglot-9403`: two one-month additions are not a two-month addition at a month end. `sqlglot-9542`: a NOT NULL column read through a LEFT JOIN can be NULL, so `x OR NOT x` still filters. `sqlglot-9518`: a window moved into a correlated subquery numbers the subquery's rows. `kumosql-eval` confirms all four witnesses. At `1b2ac90` the prover refutes the first and third in every mode it can score, including contracts mode with the NOT NULL fact, and answers `unknown` for the other two.
* **Focused tests.** The other eleven fixes concern parse acceptance, printing, name resolution, lineage, types or an analysis error, or (for `RAND()`) a property that a fixed witness cannot record. `crates/kumosql/tests/upstream_intake/sqlglot.rs` checks each one through the public parser, printer, formatter, type inference, static checks, lineage tracer, pipeline, evaluator and prover, together with the controls and near misses of the accepted pairs. Lineage checks keep table reads, conditions and value sources apart, so a table that only sorts or filters is never a source of a column.
* **Follow-ups.** The lineage tracer loses a later table's column with the same name as an earlier `USING` key under `SELECT *` (#357). Static analysis misses an ungrouped column beside an aggregate that the evaluator rejects (#358). KumoSQL accepts five forms of `SELECT` without `FROM` that [SQLGlot reports BigQuery rejects](https://github.com/tobymao/sqlglot/pull/9501). We did not run them on live BigQuery (#359). The prover leaves both the month-end example and its day-based control unresolved (#360). NUMERIC division and multiplication by fractional literals return unknown types (#353).
* **Evidence limits.** The correlated window case uses a hand-derived result and local execution. Live BigQuery acceptance of the outer reference in the window's `ORDER BY` remains unverified.
* **Checked against #340 to #344.** None repeats those findings. `sqlglot-9450` puts a subquery inside `IN UNNEST(...)`, whereas #342 concerns an array path in `FROM`. The type checks use JSON, NUMERIC and DATETIME, not the typed NULL arrays of #343 or the PIVOT names of #344.

### Optional SQLGlot comparison

`crates/kumosql/tests/upstream_intake/sqlglot_compare.py` sends the same probes through a pinned SQLGlot and prints one JSON line per probe: the optimizer's output, the BigQuery text, qualified references, lineage leaves and inferred types. Version 30.40.0 is the end of the reviewed range. Version 30.35.0 is its start and shows the defects that the fixes removed. The script refuses any other version. It reads no files, writes only to standard output and sends no SQL anywhere. Run it with [uv](https://docs.astral.sh/uv/) in an isolated environment, which installs nothing system-wide:

```sh
cd crates/kumosql/tests/upstream_intake
uv run --isolated --no-project --python 3.12 --with sqlglot==30.40.0 python -I sqlglot_compare.py
uv run --isolated --no-project --python 3.12 --with sqlglot==30.35.0 python -I sqlglot_compare.py
```

`UV_CACHE_DIR` and `UV_PYTHON_INSTALL_DIR` keep uv's downloads in a scratch directory. In the 2026-12-12 run, 30.35.0 made every defect in the record except `sqlglot-9480`, which affected DuckDB only because SQLGlot's BigQuery output was already correct. 30.40.0 corrected all of them. For `sqlglot-9426`, 30.35.0 dropped the same column that KumoSQL's tracer drops. Ordinary builds and tests never run the script. KumoSQL has no Python dependency.

## Coordination

* #309 owns the broad real-world and engine regression suites. Intake adds single minimized pairs with a decision record. When #309 lands an owner suite for a family, move the intake case there and point `owner_suite` at it.
* #313 took the first SQLGlot sample (above). Its focused tests live in `crates/kumosql/tests/upstream_intake/sqlglot.rs`, in the same test target.
* A pair that should count in the four-mode benchmark moves to `bigquery_v1` under that directory's review rules, which also updates its inventory and floors.

## Limits

* The tests check the records and replay the pairs. They cannot check that a commit lies in the recorded range or that a pull request says what the record claims, because that would need the network. Reviewers check those claims with the commands in the record.
* Duplicate detection is textual. It misses renamed or reformatted pairs, and that judgment stays with the reviewer.
* Replay observes KumoSQL's evaluators and prover, not BigQuery. The expected answers are reasoned from BigQuery's documentation.
* A parser refusal supports a `no_bigquery_equivalent` exclusion but does not prove it, because the evidence is the BigQuery grammar.
