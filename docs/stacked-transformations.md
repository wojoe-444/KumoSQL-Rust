# Stacking transformations, and proving the result against the original

A clean-up is usually several steps: reduce a project, extract a repeated query into a shared model, maybe edit by hand. Every tool proves a step against *its own* starting state, so the final project is never proved against the original, and removing one hunk from a patch re-verifies nothing. Three features close that gap, and a planner chains the architectural ones. All of them work in memory and read only the states you name; the one write is `apply-plan --write`.

| You want to | Use |
| --- | --- |
| leave one move out of a reduction, or keep one action as written | `reduce --exclude-move ID`, `reduce --pin ACTION` |
| re-prove any edited state (a patch with a hunk removed, a hand edit, another branch) against its base | `kumosql verify --base BASE --head HEAD --keep ...` |
| apply several steps and prove the **final** state against the **original** in one step | `kumosql apply-plan PROJECT --plan plan.json` |
| get a proved plan for stand-in replacement, shared cubes, shared models and a dead-upstream sweep (dry run) | `kumosql plan-refactor PROJECT --keep ...` |

## Excluding and pinning moves

Every move of the rewrite search has a stable id: `m-` and ten hexadecimal digits of the SHA-256 of the move's text (`fold stg_orders into fct_sales`). The `reduce` document lists them in `move_details` (`{id, move}`, in the order taken), additively next to `moves`. The id depends only on the move's text, which names the tables it touches, so it is the same on every run of the same project and options.

```sh
kumosql reduce . --keep fct_sales --keep fct_returns          # read move_details
kumosql reduce . --keep fct_sales --keep fct_returns --exclude-move m-1f0c2a9b7e
```

The search never takes an excluded move. It does not edit the answer afterwards: it goes on from the state before the move and takes the best remaining move there, so every move of the new answer was proved against the state it was applied to, and a move that only made sense after the excluded one is simply not offered. The patch is then re-verified like any other: the patched project is loaded again in memory and every kept output re-proved. If that fails, the document says so (`verified: false`, with the reason in `diagnostics`). `excluded_moves` reports what became of each exclusion: `excluded` (the search met the move and left it out) or `not_found` (no such move came up: the id may belong to another project or other options). An exclusion also belongs to the identity of a `--resume` state, so a state saved with other exclusions is refused.

`--pin ACTION` (repeatable; a name or path, as for `--keep`) keeps an action exactly as written, with everything it reads: it is never rewritten, folded or deleted. The document lists the pinned keys in `pinned` and in `fixed`. A name that is not an action is an input error.

## verify

```sh
kumosql verify --base origin/main --head . --keep fct_sales --keep fct_returns
kumosql verify --base ./original --head ./edited-copy --keep auto
```

Each side is a project folder or a git revision (a branch, tag, commit id, `origin/main`; `git:<name>` forces a revision, `--repo DIR` names the repository folder), read as `change-report` reads them: a read-only `git` subprocess on this computer, committed files only, nothing fetched or written. The command re-proves every kept output of the head against the base with the machinery `reduce` uses to re-verify its own patch: the head is loaded in memory, an edited model is proved against its previous version with the models both sides agree on left as opaque tables (composition), and a model that is the same text over equal inputs is equal by congruence.

The document `kumosql/verify/v1` has one entry in `outputs` per kept output with a `label`: `proven`, `proven_with_assumptions` (the `assumptions` say on what), `unchanged`, `unknown` (nothing is claimed; `reason` says why) or `missing` (the head has no such action). A table kept as written that the head changed, and an assertion that guards a kept input and that the head dropped, appear as extra entries (roles `read_as_written` and `retained_assertion`). `verdict` is the weakest label and `verified` is false when any output is `unknown` or `missing`. A head that does not load proves nothing: every output is `unknown` and `diagnostics` says why. `diff` is the base-to-head change.

`--keep` takes names, `auto`, a `--keep-file` and `--usage` exports as in `reduce`; `--schema`, `--compiled` (the base's compiled graph) and `--timeout-seconds` are as in `reduce`.

## Plans and apply-plan

A plan lists the transformations in order. Its JSON Schema is `kumosql schema apply-plan`, under `$defs.plan` (also shipped as `crates/kumosql-api/schemas/v1/requests/plan.schema.json`, input format `reduction-plan`):

```json
{
  "schema": "kumosql/plan/v1",
  "keep": ["fct_sales", "fct_returns"],
  "steps": [
    {"op": "reduce", "exclude_moves": ["m-1f0c2a9b7e"], "pin": ["stg_orders"], "factor": false},
    {"op": "extract_shared_model", "group": "all"},
    {"op": "edit", "files": {"definitions/old_report.sqlx": null}},
    {"op": "replace_stand_in", "contract": "all", "stand_ins": ["contracts/"]},
    {"op": "apply_cube_plan", "existing_tags": ["cube"]}
  ]
}
```

* `reduce`: [`reduce`](cli.md) on the current state with the plan's keep list (and `rewrite`, `factor`, `new_table_type`, `max_seconds`, `max_attempts`, `exclude_moves`, `pin`). Applied only when that reduction verified against the state it started from; otherwise the step reports `not_applied` and the state is unchanged.
* `extract_shared_model`: [`shared-models`](refactor.md) for one group id, or `all` for the groups the step starts with, each once (with `name`, `kind`, `min_nodes`). Applied when the patch loads.
* `edit`: whole files replaced, added (text) or deleted (`null`): a hand edit written down in the plan. Nothing about it is trusted.
* `apply_cube_plan`: [`cube-plan`](cube-plan.md) and its SQLX emission, in memory. `request` is an inline `kumosql/cube-plan-request/v1` request; without one the outputs are the project's aggregate models (as `cube-plan --existing` reads them). `existing_schemas`, `existing_names`, `existing_tags`, `conventions` (a convention document) and `schedules` (tag to `HH:MM` or a daily cron expression) are the options of `cube-plan`. Applied only when at least one consumer is rewritten onto a cube and the result loads; only the cubes those consumers read are added. The detail lists `cubes`, `consumers` (with each verdict), `build_order` and `savings`.
* `replace_stand_in`: moves the readers of a stand-in table onto its canonical table under a `kumosql/stand-in/v1` contract. `stand_ins` names contract files or folders (read relative to the current folder; `apply-plan --stand-ins` adds more) and `contract` picks one id, or `all`. A reader moves only when it reads nothing but the contract's keys and mapped columns, and only under `--admit data`: the contract's row equality is a data fact the proof cannot check, so it becomes an assumption of every output that reads a moved reader (`stand-in contract <id>: ...`). A contract is used only with `mode: equivalent`, `key_coverage: exact`, no tolerance and no preconditions. Every contract that is not used is listed in `stand_in_checks` with typed reasons (`data_not_admitted`, `mode_not_equivalent`, `key_coverage_unverified`, `tolerance`, `preconditions_unverified`, `consumer_not_compliant`) and a read-only check query built from the contract alone, to run yourself before admitting it.

`kumosql apply-plan PROJECT --plan plan.json [--keep NAME] [--admit CATEGORIES] [--write]` (`--plan -` reads stdin; `--admit` as for [`reduce`](cli.md#reduce-and-minimize-execution-admission), so `--admit universal,execution` lets the final proof rest on `CURRENT_DATE`-style calls with the `stable_query` assumption listed) applies the steps in memory, one after the other, and then proves every kept output of the **final** state against the **original** files. The document `kumosql/apply-plan/v1` has `steps` (what each did, and `step_verdict`, that step's own check against its own start), and `outputs`, one final verdict per kept output with the labels of `verify`, plus the original-to-final `diff`.

### Why the verdict can be trusted

The final verdicts come only from that last proof of the final state against the original files. The `step_verdict`s are information about each step's own start and end states and are never combined into the answer. Two steps that are each proved against their own start can still leave a project that differs from the original (an earlier step was not equal to the original, or a hand edit sits between them): the final proof never looks at the steps, so it sees the difference and the output is `unknown`. The tests build exactly that case: a reduction, a hand edit that changes a filter, then an extraction that is proved against the edited state. Both steps report `proven`; the final verdict for the edited output is `unknown`.

### Writing

Nothing is written unless `--write` is given, and then only into a project **folder** (not a revision), only when every kept output of the final state is proved against the original, and only if every file the plan touches still has the content the plan started from. The writes go through the same checked path as `ProjectReduction::apply` (`kumosql_core::fs_paths`, relative paths validated, nothing written when any check fails). If the final state is not proved, `applied` is false and `notes` says why.

### How a stand-in replacement is proved

The final proof is not weakened for a moved reader. It is split in two. First the **original** is proved against the original with each moved reader's stand-in replaced by the projection of the stand-in it reads (`SELECT keys, mapped columns FROM stand_in`): an ordinary proof, so a reader that reads more of the stand-in than the contract maps is caught. Then the **final** state is proved against the original with that projection read from the canonical table (columns renamed), which is the contract applied as written. Each output takes the weaker verdict of the two, and an output that reads a moved reader carries the contract as an assumption, so its label is at best `proven_with_assumptions`.

## plan-refactor

```sh
kumosql plan-refactor . --keep fct_sales --keep fct_returns --usage exports/jobs.csv \
  --stand-ins contracts/ --admit universal,data
```

A dry run that writes nothing. It tries four stages on the project, in this order, each on the state the previous ones left:

1. `stand_ins`: a `replace_stand_in` step over the `--stand-ins` contracts.
2. `cube_plan`: an `apply_cube_plan` step (`--cube-request`, `--existing-schema`, `--existing-name`, `--existing-tag`, `--conventions`, `--schedule` as for `cube-plan`); kept only when the plan saves cost.
3. `shared_models`: an `extract_shared_model` step for every repeated query; the near-duplicate selects it found are listed as opportunities.
4. `dead_upstream`: a `reduce` step with `rewrite: false`, which deletes what nothing kept reads any more.

A stage goes into the plan only when it applied and every kept output and `--usage` reader of the resulting state still proves against the original; otherwise `stages` says why not (`no_input`, `no_change`, `not_applied`, `not_proved` with the outputs in `unproved`, `no_savings`). The tables of the `--usage` exports are kept like outputs, so a table something outside the project reads is never dropped. The assembled plan is then run once more through `apply-plan` from the original, and the document `kumosql/plan-refactor/v1` reports that run: `applied: false`, `plan` (the `kumosql/plan/v1` document, or null when no stage changed anything), `keep`, `usage_exports`, `verified`, `verdict`, `stages`, `steps`, `outputs`, `assumptions`, `diagnostics`, `actions` (before and after), `files`, `changed_files`, `diff`, `notes`, `evidence`, and `stand_in_checks` when a contract was not used.

The plan reproduces the result exactly: `kumosql plan-refactor ... | jq .plan | kumosql apply-plan PROJECT --plan - --usage ... --admit ...` gives the same files, verdicts and diff (pass the same `--usage` and `--admit`, which the plan does not carry), and `--write` then writes it.

## In Rust

`kumosql_api::verify`, `kumosql_api::apply_plan` and `kumosql_api::plan_refactor` run the commands. The engine is `kumosql_refactor::project_reduction::verify::verify_states(base_files, head_files, keep, options)` and `kumosql_refactor::project_reduction::stack::{parse_plan, apply_plan, apply_plan_with}` over project files held in memory (`apply_plan_with` takes the stand-in contracts in `PlanInputs`), and `kumosql_refactor::project_reduction::plan_refactor` is the planner. `ReduceOptions::exclude_moves` and `ReduceOptions::pin` are the options of `reduce`, and `kumosql_refactor::table_minimizer::move_id` computes an id.
