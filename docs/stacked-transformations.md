# Stacking transformations, and proving the result against the original

A clean-up is usually several steps: reduce a project, extract a repeated query into a shared model, maybe edit by hand. Every tool proves a step against *its own* starting state, so the final project is never proved against the original, and removing one hunk from a patch re-verifies nothing. Three features close that gap. All of them work in memory and read only the states you name; the one write is `apply-plan --write`.

| You want to | Use |
| --- | --- |
| leave one move out of a reduction, or keep one action as written | `reduce --exclude-move ID`, `reduce --pin ACTION` |
| re-prove any edited state (a patch with a hunk removed, a hand edit, another branch) against its base | `kumosql verify --base BASE --head HEAD --keep ...` |
| apply several steps and prove the **final** state against the **original** in one step | `kumosql apply-plan PROJECT --plan plan.json` |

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
    {"op": "edit", "files": {"definitions/old_report.sqlx": null}}
  ]
}
```

* `reduce`: [`reduce`](cli.md) on the current state with the plan's keep list (and `rewrite`, `factor`, `new_table_type`, `max_seconds`, `max_attempts`, `exclude_moves`, `pin`). Applied only when that reduction verified against the state it started from; otherwise the step reports `not_applied` and the state is unchanged.
* `extract_shared_model`: [`shared-models`](refactor.md) for one group id, or `all` for the groups the step starts with, each once (with `name`, `kind`, `min_nodes`). Applied when the patch loads.
* `edit`: whole files replaced, added (text) or deleted (`null`): a hand edit written down in the plan. Nothing about it is trusted.

`kumosql apply-plan PROJECT --plan plan.json [--keep NAME] [--admit CATEGORIES] [--write]` (`--plan -` reads stdin; `--admit` as for [`reduce`](cli.md#reduce-and-minimize-execution-admission), so `--admit universal,execution` lets the final proof rest on `CURRENT_DATE`-style calls with the `stable_query` assumption listed) applies the steps in memory, one after the other, and then proves every kept output of the **final** state against the **original** files. The document `kumosql/apply-plan/v1` has `steps` (what each did, and `step_verdict`, that step's own check against its own start), and `outputs`, one final verdict per kept output with the labels of `verify`, plus the original-to-final `diff`.

### Why the verdict can be trusted

The final verdicts come only from that last proof of the final state against the original files. The `step_verdict`s are information about each step's own start and end states and are never combined into the answer. Two steps that are each proved against their own start can still leave a project that differs from the original (an earlier step was not equal to the original, or a hand edit sits between them): the final proof never looks at the steps, so it sees the difference and the output is `unknown`. The tests build exactly that case: a reduction, a hand edit that changes a filter, then an extraction that is proved against the edited state. Both steps report `proven`; the final verdict for the edited output is `unknown`.

### Writing

Nothing is written unless `--write` is given, and then only into a project **folder** (not a revision), only when every kept output of the final state is proved against the original, and only if every file the plan touches still has the content the plan started from. The writes go through the same checked path as `ProjectReduction::apply` (`kumosql_core::fs_paths`, relative paths validated, nothing written when any check fails). If the final state is not proved, `applied` is false and `notes` says why.

## In Rust

`kumosql_api::verify` and `kumosql_api::apply_plan` run the commands. The engine is `kumosql_refactor::project_reduction::verify::verify_states(base_files, head_files, keep, options)` and `kumosql_refactor::project_reduction::stack::{parse_plan, apply_plan}` over project files held in memory. `ReduceOptions::exclude_moves` and `ReduceOptions::pin` are the options of `reduce`, and `kumosql_refactor::table_minimizer::move_id` computes an id.
