# CI gates with a stored baseline

A large pull request can add thousands of lines of SQL and raise complexity or duplication sharply, and a plain report flags nothing. A **baseline** is the project's quality score stored in a file you commit. Gates then compare a run with it, and a pull request that makes the project measurably worse fails the check, while the debt that was already there does not.

```sh
# once, on the main branch: store the baseline and commit it
kumosql baseline write analytics --out analytics/kumosql-baseline.json

# on every pull request
kumosql untangle analytics --baseline analytics/kumosql-baseline.json \
    --fail-on-regression --tolerance 0.5 --fail-on new-findings
kumosql change-report origin/main HEAD --fail-on behavior_change

# after a clean-up merged: ratchet the baseline down
kumosql baseline update analytics --baseline analytics/kumosql-baseline.json
```

Everything is local and offline. The one thing these commands write is the baseline file, and only where you say so (see [side effects](#side-effects)).

## What the baseline holds

`kumosql baseline write` scores the project exactly as [`untangle`](cli.md#untangle-groups-axes-and-noise-control) does and stores:

- `total_score`, and the **weighted score of each of the six axes** (`complexity`, `duplication`, `depth`, `wrappers`, `filter_drift`, `orphans`). Weights come from `score_weights` in [`kumosql.yaml`](config.md).
- the **score of each group** of each grouping (`--group-by tag|tag-group|folder|schema`, default `folder`), with its weighted score per axis.
- the **fingerprint of every finding**, with its kind, axis and model keys. Every finding is stored, whatever `--top`, `--kinds` or `--min-nodes` would hide.

```json
{
  "schema": "kumosql/baseline/v1",
  "total_score": 5.5,
  "axes": { "complexity": 4.0, "depth": 0.0, "duplication": 0.0, "filter_drift": 0.0, "orphans": 0.0, "wrappers": 1.5 },
  "group_by": ["folder"],
  "groups": [ { "by": "folder", "group": "marts", "score": 2.0, "axes": { "complexity": 2.0, "...": 0.0 } } ],
  "findings": [ { "fingerprint": "f846ab3dbac8a99d", "kind": "wrapper_model", "axis": "wrappers", "models": ["acme.shop.stg_orders"] } ]
}
```

The file is **deterministic**: keys and lists are sorted (groups by grouping and name, findings by fingerprint), scores are rounded to four decimals, and there is no timestamp, no absolute path, no file name and no KumoSQL version. The same project gives the same bytes on every run and on every machine, so the file diffs cleanly in review. It ends with a newline.

The scores depend on what you score with. Give `baseline write` and the gates the same `--usage`, `--generated-tag`, `--generated-path` and `--compiled` inputs, and the same `kumosql.yaml` (tag groups and score weights). A KumoSQL release that changes how a score is computed is a reason to run `baseline update`.

### The finding fingerprint

A finding's fingerprint is 16 hex characters of a SHA-256 digest over three things:

1. the **finding kind** (`exact_duplicate`, `orphan_model`, ...),
2. a **normalized content key**: the canonical form of the SQL the finding is about, the same form the duplicate and expression analyses compare (whitespace, keyword case, comments and operand order do not matter; literals are normalized). It is empty for kinds that the models alone describe, such as a wrapper model or an orphan,
3. the **model keys** of the finding, sorted.

It contains **no line number, no file position and no rank**. Moving code inside a file, adding comments, re-wrapping a query, reordering models or editing an unrelated model leaves it alone, so those edits never create a "new" finding. Renaming a model, changing the repeated logic itself, or adding a model to a group of copies gives a new fingerprint, which is a new finding. A near-duplicate finding is identified by its models only, so it stays the same while the copies drift.

## Gates on `untangle`

Gate flags need `--baseline FILE`. The report is always printed in full, with a `gates` array (see [the output](#the-output)); a tripped gate only changes the exit status.

| Flag | Trips when |
| --- | --- |
| `--fail-on-regression` | An axis, or a group of a grouping the baseline holds, scores worse than the baseline by more than `--tolerance` score points (default 0). Groups that the baseline does not know are not compared: the axes already count their models. |
| `--tolerance X` | Sets the tolerance of `--fail-on-regression`. |
| `--max-score-delta N` | `total_score` rose by more than N over the baseline. |
| `--fail-on new-findings` | A finding's fingerprint is not in the baseline. `--fail-on new-findings:KIND` looks at one finding kind only (repeatable for several kinds). |

Findings already in the baseline never trip `new-findings`, however many remain. A finding covered by a live suppression (`--suppressions`) is not new either. `--top`, `--kinds` and `--min-nodes` only shape the printed list: the gates look at every finding.

The run scores with the groupings that the baseline holds, in addition to any `--group-by`, so the groups can be compared; the report's `groups` then include them.

Several gates can be asked for at once. Each failed gate prints one line on stderr:

```text
kumosql: gate fail-on-regression failed: axis complexity rose by 2.0000 (baseline 4.0000, now 6.0000); group folder/marts rose by 2.3750 (baseline 2.0000, now 4.3750) (tolerance 0)
kumosql: gate max-score-delta failed: the total score rose by 2.3750, over the limit of 1 (baseline 5.5000, now 7.8750)
kumosql: gate new-findings failed: 1 new finding(s): repeated_expression 19355a6269f13bcd (acme.reporting.fct_returns, acme.reporting.fct_sales)
```

## Protected outputs: `change-report --fail-on behavior_change`

`change-report` [classifies](cost-and-change-reports.md) each modified model as `config_only`, `refactor`, `behavior_change` or `unclassified`. `--fail-on behavior_change` trips when a **protected output** has the class `behavior_change`. The protected outputs are the ones the rest of KumoSQL already knows: the `protected.schemas` and `protected.names` globs of [`kumosql.yaml`](config.md), or `--protect-schema GLOB` and `--protect-name GLOB` (a flag replaces the file's list, as for `reduce`). A name glob is tried against the model name, `schema.name` and the model key, case-insensitively.

```sh
kumosql change-report origin/main HEAD --fail-on behavior_change --protect-schema 'reporting_*'
# kumosql: gate behavior_change failed: 1 protected output(s) changed behavior: reporting.fct_sales
```

`unclassified` is not `behavior_change`: a change the classifier could not decide does not trip the gate. Added and removed models have no class and never trip it. Without any protected output the flag is an input error (status 2), because it could never trip. `ci-check` has its own gate (`--fail-on-unproven`) and is not changed.

## `baseline write` and `baseline update`

`kumosql baseline write <project-dir> [--out FILE] [--force]` stores the baseline. Without `--out` the file is `kumosql-baseline.json` inside the project folder; for a git revision as `<project-dir>`, `--out` is required. An existing file is replaced only with `--force` (otherwise it is an input error that points to `baseline update`). It takes `--group-by`, `--usage`, `--compiled`, `--generated-tag` and `--generated-path` like `untangle`, and reads `kumosql.yaml` the same way.

`kumosql baseline update <project-dir> --baseline FILE [--accept-regressions] [--dry-run]` scores the project again and refreshes the file. The `kumosql/baseline-update/v1` document lists what `improved` (scores that fell, largest first), what `regressed`, and the findings that were `findings_resolved` or are `findings_new`. It keeps the groupings the file was written with.

An update **never silently accepts a regression**. When a score rose or a finding is new, nothing is written, the document is printed with `refused` set and the exit status is 3 (`kumosql: gate baseline-update failed: ...`). `--accept-regressions` records them anyway, for the case where a regression is a decision. When nothing changed, nothing is written (`written: false`).

`--dry-run` prints the same document with `dry_run: true`, has the exit status that the update would have, and writes nothing.

## Exit status

| Status | Meaning |
| --- | --- |
| `0` | No gate tripped. |
| `3` | A gate tripped (including `metrics consistency --fail-on new-metric-divergence` and a refused `baseline update`). The document was printed in full. |
| `2` | An input error: a gate flag without `--baseline`, a baseline file that is missing or not a `kumosql/baseline/v1` document, an unknown finding kind, `--fail-on behavior_change` without protected outputs, and every other input error of the command. |
| `1` | An internal error. |

CI can tell "the code got worse" (3) from "the check could not run" (2). All gates go through one place in `kumosql-api` (`gates.rs`), so the status and the stderr line have the same shape everywhere.

## The output

`untangle` and `change-report` add an optional `gates` array (absent without gate flags). Each entry: `gate` (`fail-on-regression`, `max-score-delta`, `new-findings` or `behavior_change`), `passed`, `measured` (the largest rise of a score, the rise of the total, the number of new findings or of changed protected outputs), `threshold` (the tolerance, N or 0), `offenders` (an axis, group, finding or model each, with `baseline`, `current` and `delta` for a score) and a one-line `message`. The change is additive to `kumosql/untangle/v1` and `kumosql/change-report/v1`.

`baseline write` prints `kumosql/baseline-write/v1` (the file's name, a summary of its contents and the files that could not be read) and `baseline update` prints `kumosql/baseline-update/v1`. Both carry the usual `config` and `project` members.

## Side effects

`baseline write` and a successful `baseline update` **write one file**: `--out` (or `--baseline`), or `kumosql-baseline.json` inside the project folder when `baseline write` is given no `--out`. That is the whole point of the command: the file is meant to be committed. It is written next to its final name and renamed, through the extended-path helpers, so a failed run leaves no half file. Nothing else is written, no network is used, and the baseline holds model keys and scores only, never SQL or paths. The gates on `untangle` and `change-report` write nothing.
