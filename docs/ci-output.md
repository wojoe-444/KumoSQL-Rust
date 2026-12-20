# Markdown and SARIF output for pull requests

`change-report`, `untangle` and `project-checks` print JSON by default. With `--format markdown` they print a pull request comment, and with `--format sarif` a SARIF 2.1.0 file that code scanning turns into annotations on the changed lines. `metrics consistency` has had both formats since [metric consistency](metric-consistency.md#pull-request-comment-and-sarif); `ci-check` writes a redacted comment from a change report. All of them are built on one shared module, `kumosql_core::ci_output`.

```sh
kumosql change-report origin/main HEAD --format markdown --json-link "$ARTIFACT_URL/change-report.json" > comment.md
kumosql change-report origin/main HEAD --format sarif > change-report.sarif
kumosql untangle origin/main --compare HEAD --format markdown --max-chars 20000
kumosql project-checks . --format sarif > project-checks.sarif
```

The Markdown and SARIF are made from the command's own JSON document and nothing is computed again, so they always agree with the JSON they link to. Both are plain text on stdout; they have no JSON Schema (the JSON document keeps its schema, and `--format json` is the default). Nothing is written to a file and nothing is sent anywhere: a workflow posts the text itself.

## Flags

| Flag | Meaning |
| --- | --- |
| `--format json\|markdown\|sarif` | The output. Default `json`. |
| `--json-link URL` | An `http://` or `https://` link to the full JSON document (for example the CI artifact). The Markdown ends with `Full report: [kumosql/<command>/v1 JSON](URL).` Without it the text names the JSON document and the command that writes it. Anything else is an input error (status 2). |
| `--max-chars N` | The most characters of the Markdown, from 200 to 1,000,000. Default 60,000: GitHub rejects a comment over 65,536 characters, and this leaves room for text a workflow adds. Not used by SARIF. |

The limit is a flag only. It is not a `kumosql.yaml` key: a workflow that wants another size passes it on the command line.

## Markdown

A head with a one-line summary and a table, then one collapsible `<details>` block per item, then the link sentence.

| Command | Table | Details |
| --- | --- | --- |
| `change-report` | One row per changed model: class (`behavior change`, `refactor`, `config only`, `unclassified`, `added`, `removed`), verification label, number of downstream models (with `+` when the list is incomplete), number of external consumers, changed lineage columns | Per model: verification and reason, the class evidence, the source file and line, columns added or removed, reads added or removed, definition changes, downstream models, and each external consumer with its type, reason and affected columns. Then metric-consistency findings and readers of tables in neither snapshot. |
| `untangle` | One row per score axis: weight and score, or with `--compare` the score before, after and the delta | One block per finding kind with the listed findings, and with `--compare` the score change per group. Cycles are counted in the head. |
| `project-checks` | One row per check with findings: the count and what it means | One block per check: how to fix it and each finding with its file and line |

Rows are ordered by importance (removed models, behavior changes, unclassified, refactors, config-only, added) and then by name, so the first rows are the ones a reviewer needs.

**The size cap never cuts a row or a block in the middle.** The table may take up to half of the limit; rows past that are left out whole and the text says how many. Detail blocks are added in order until the next one would not fit with room for the closing lines; the rest are left out whole, with `Output truncated to fit a pull request comment: N more detail section(s) are not shown.` The link sentence is always written. The full information is always in the JSON.

## SARIF

SARIF 2.1.0 with one run. `runs[0].tool.driver` is `kumosql` with its version and a rule for every kind of finding, sorted by id. The `$schema` member is a constant string; the file is never fetched or validated at run time.

Every result has `ruleId`, `level` (`error`, `warning` or `note`), `message.text`, a `partialFingerprints` entry so code scanning can follow the finding across runs, and a location: `artifactLocation.uri` is the project-relative path of the **source file** (`definitions/fct_sales.sqlx`, forward slashes, `uriBaseId` `%SRCROOT%`) and `region.startLine` the 1-based line in that file, never a line of the compiled SQL.

| Command | Rules | Where the finding points |
| --- | --- | --- |
| `change-report` | `change-report/behavior-change`, `change-report/unclassified-change`, `change-report/model-removed`, `change-report/external-consumer`, `change-report/metric-consistency` | The model's file, at the first line of the file that differs from the base. An added model points at line 1. A refactor or config-only change is not a finding. |
| `untangle` | `untangle/<kind>` for each finding kind (`exact_duplicate`, `wrapper_model`, ...) | The file of the first model the finding names (the others are related locations), **without a line**: untangle findings are about whole models and carry no line. |
| `project-checks` | One rule per check (`join_key_type_mismatch`, `disabled_read_by_enabled`, ...) | A `join_key_type_mismatch` finding points at the line of the join condition. Other checks point at the model's file **without a line**. |

**Lines.** A location has a `region` only when the line is known and is a line of the source file. When it is not (whole-model findings, a condition inside a `${...}` interpolation, a snapshot whose files could not be read), the location names the file only, which SARIF allows. The `change-report` line is the first line where the head file differs from the base file, found by comparing the two files as read; it is omitted when either file could not be read.

**Results without a file.** Code scanning needs a file for each result, so a finding that belongs to no file (for example a finding about a name declared in several datasets) is left out of the SARIF. The run's `properties.resultsWithoutFile` counts them, and the JSON and Markdown still list them.

**Messages.** A message holds the model name and the same one-line explanation the JSON gives (the class evidence reason, the finding line). It adds no SQL and no literal values. `ci-check` remains the redacted variant for a comment that must carry no model detail at all.

**Validating.** The tests check the output against a vendored subset of the SARIF 2.1.0 schema (`crates/kumosql-cli/tests/fixtures/sarif-2.1.0-subset.schema.json`: the same names, types, required members and constraints for the members KumoSQL writes) and against a structural check of everything code scanning requires. Upload with the code scanning action of your platform; results appear as annotations on the pull request.

## Determinism

The same document gives the same bytes. Rules and results are sorted (by rule, file, line and message), table rows and blocks by a fixed order, numbers are rounded to two decimals, and there is no timestamp, no absolute path and no machine name. Paths use forward slashes on every OS. Two runs of the same command on the same inputs print byte-identical Markdown and SARIF.

## Library

The pieces are in `kumosql_core::ci_output`: `fit_sections` (add sections until the limit, never half a section), `table`, `details`, `cell` (text made safe for a table cell), `json_link_sentence`, `truncation_note`, `hard_limit` and `cap_at_line` for Markdown; `SarifRule`, `SarifResult`, `SarifLocation`, `sarif_document` and `sort_results` for SARIF; `check_sarif_shape` checks a document against what code scanning requires. In `kumosql-api` a request is printed in another format by wrapping it: `Request::Rendered(Box::new(RenderedRequest { request, format, json_link, max_chars }))` with the `change-report`, `untangle` or `project-checks` request inside.
