# Project reduction: the smallest Dataform project that keeps chosen outputs

Point KumoSQL at a Dataform project and name the outputs you need. It returns the smallest project it can **prove** still produces each of them under the same name with the same output (the same columns in the same order and the same rows), as a patch on the project's `.sqlx` files:

- actions no kept output needs are deleted, with the declarations and assertions that only they used;
- single-use intermediates are folded into their readers, equal tables merged, columns nobody reads pruned;
- a query repeated in several places becomes one new shared table;
- each remaining query is simplified.

Every step is kept only when each kept output is proved equal to the original. A step the prover cannot prove is rejected, so the worst outcome is the project with only the unneeded actions removed. The patch is then applied to a copy of the project, loaded again and every kept output re-proved before it is returned.

## Use it

- **CLI:** `python -m kumosql reduce-project DIR --keep NAME [--keep NAME ...]` prints the result as JSON and changes no file (preview by default). `--patch FILE` (or `--patch -` for stdout) writes the unified diff, which `git apply` accepts; `--write` is the only option that edits `DIR`: it applies the patch (only when it verified). Other options: `--drop-only` (delete what the kept outputs do not need and rewrite nothing), `--keep-assertions`, `--strict`, `--no-factor`, `--table-type view|table` (the type of new shared tables), `--max-seconds` (default 300), `--timeout-ms` (per proof). The exit code is 0 when the reduction verified, 1 when it did not and 2 on bad input.
- **UI:** the **Reduce** page lists the actions of the loaded project (searchable). Tick the outputs to keep, choose **Drop only**, **Keep assertions**, **Strict** and the type of new shared tables (**View** or **Table**), and press **Run**. The reduction runs in the background on a copy of the loaded project's files (nothing is written to your project) and stops after at most 120 seconds. The result shows the verdict, actions and complexity before and after, one check per kept output, what was removed, which assertions were dropped, what changed, what was added, what was kept as written and why, the moves the prover rejected, and the diff with **Copy** and **Download**. It needs a project loaded with its files (reload it if the page asks) and the solver turned on in Settings.
- **API:** `GET /api/reduce` lists the actions (`key`, `name`, `schema`, `kind`, `path`, `tags`, `disabled`); `POST /api/reduce/run` with `{"keep": [keys], "drop_only"?, "keep_assertions"?, "strict"?, "table_type"?, "max_seconds"?}` starts the job (a key that is not an action, a non-boolean option, a `table_type` other than `view` or `table`, or `max_seconds` outside 1 to 600 is HTTP 400; so is a second run while one is running); `GET /api/reduce/status` returns `idle`, `running` (with `line` and `elapsed`), `done` (with `result`, the JSON `ProjectReduction.to_json()` returns) or `error`. The routes live in `kumosql.reduction_app` and use the same session token as every other API call.
- **Python:** `kumosql.project_reduction.reduce_project(root, keep, ...)` returns a `ProjectReduction`: `.files` (each a `FileChange` with `path`, `action` add/modify/delete, `before`, `after` and `.diff()`), `.patch()`, `.apply(root)`, `.proofs` (per kept output: `unchanged` or `proved`, with the prover's assumptions), `.removed` and `.dropped_assertions` (each with the reason), `.changed`, `.added`, `.fixed` (actions kept exactly as written, with the reason), `.checks`, `.moves`, `.rejected_moves`, `.score_before`/`.score_after`, `.actions_before`/`.actions_after`, `.verified`, `.notes` and `.to_json()`. The JSON carries the [Shared models](shared-models.md) patch shape: `diff`, `changed_files`, `verdict` (`proven`, `proven_with_assumptions` or `unknown`), `assumptions`, `diagnostics` and `checks` (one per kept output, role `kept`, and per surviving table with assertions, role `checked`). `source_columns` adds columns and keys of declared sources (the format `minimize_tables` takes) when the project does not say them.
- **Kept outputs** are named by key (`project.dataset.name`), `dataset.name`, name or file path. An unknown or ambiguous name, or a declaration, raises `ReductionError`.

The score is `project_score`: the [table-minimization complexity](table-minimization.md#complexity) of every action's SQL plus one per action. Declarations are not actions.

## What stays, what goes

An action stays when a kept output reads it, directly or through other actions, or lists it in `dependencies`. An operations script (or a model's `pre_operations`/`post_operations`) stays when what it writes is not known, when it writes a table a staying action reads, or when it creates a function or procedure a staying action calls; one whose writes are all known and unread is deleted. A declaration stays when a staying action reads it.

These are never rewritten. They stay exactly as written, and every table they read is kept and proved unchanged:

- incremental tables, whose rows depend on earlier runs;
- operations, and models with `pre_operations` or `post_operations`;
- models whose `${...}` expressions depend on the file they are written in (`self()`, `when(incremental(), ...)`, constants from a `js` block);
- models that are not a single query;
- actions that JavaScript in `definitions/` names, and actions another staying action lists in `dependencies` (these keep their output, but may be rewritten).

`${dataform.projectConfig.vars.X}` and constants from `includes/` mean the same in every file, so models that use only these can be folded and moved. The prover treats each one as an unknown constant: a query with a project variable is never taken to equal one with the variable's current value, since a run can override it.

**Assertions.** An assertion is a data-quality guard, so the reduction never drops one that guards a table a kept action reads. A standalone assertion stays when it reads a table that a kept output (or an action the kept outputs need) reads, directly or through an intermediate the reduction folds: a declared source a kept model joins, a model, or a kept output itself. Everything the assertion reads stays too. If every table the assertion reads is kept as written, the assertion stays as written; otherwise its query may change only when proved to return the same rows. An assertion that reads a table with a declared key or NOT NULL column (`source_columns`, `--schema`) always stays as written: a proof under a fact must never rewrite the check of that fact. An assertion goes only when it checks nothing a kept action reads, and then `dropped_assertions` gives `why`, a `code` (`checks_nothing`, `checks_unneeded_tables`) and the tables it `checks`. A table with `assertions` in its config that a kept action reads stays as a table (it is not folded away, so its assertions keep running) and columns its config names are never pruned; when the table itself is not needed, its config assertions are listed as dropped with the code `table_removed`. `--keep-assertions` (Python `keep_assertions=True`) is the default behaviour. `--keep-assertions strict` (Python `keep_assertions="strict"`, Rust `ReduceOptions::assertions = AssertionMode::Strict`) never drops any assertion, standalone or in a config, and keeps everything each reads.

`retained_assertions` lists every assertion that stays: `model`, `path`, `kind` (`assertion` or `config_assertions`), `handling` (`as_written` or `proved_same_rows`) and `kept_by`, the dependencies that keep it: `checks_kept_input` (the checked `table` and the actions that `read_by` it), `checks_kept_action` (the table is a kept output itself), `config_assertions_on_kept_table`, `named` (named in `--keep`, or listed in the `dependencies` of an action that stays), `supplies_fact` (it states a declared key or NOT NULL column) and `strict_mode`. `assertion_mode` is `guarding` or `strict`.

**Inline assertions of an intermediate.** In the default `guarding` mode, an intermediate table (a `table` or `view`, not a kept output, not kept as written) whose config `assertions` are all literal (`uniqueKey`/`uniqueKeys`, `nonNull`, `rowConditions`) is not pinned when its checks can go elsewhere. The search may fold or merge it like any other intermediate (while it exists it must still be proved equal), and when it does, every check is settled before the patch is offered:

- `subsumed`: a table that stays is proved to return the same rows as the removed table on the columns the check reads (a bag proof of `SELECT cols FROM removed` against `SELECT cols FROM survivor`), and its own config already states the check or a stronger one (a unique key on a subset of the columns, the same NOT NULL column, the same row condition). This needs no flag.
- `migrated` to `config` (`--migrate-assertions`, Python `migrate_assertions=True`, Rust `ReduceOptions::migrate_assertions`): the same proof holds, and the checks the survivor lacks are added to its `config { assertions: {...} }`.
- `migrated` to `standalone` (`--migrate-assertions`): no survivor carries the rows (the grain changed, the column was renamed or filtered away), so the checks are written as new `type: "assertion"` files next to the removed table, with its tags: `<name>_assertions_uniqueKey_<n>.sqlx` per unique key and `<name>_assertions_rowConditions.sqlx` for the NOT NULL columns and row conditions, in the shape Dataform generates. Each queries the removed table's own SQL, with every table it read that the patch removes or rewrites inlined as written, so it checks exactly the rows the inline assertions did. A declaration such an assertion reads is kept.

A table whose checks cannot all be settled stays (a note says so and the search runs again with it kept), so no check is ever lost. Without `--migrate-assertions` only `subsumed` is possible, and a table no survivor subsumes stays as before. `--keep-assertions strict` keeps every table with config assertions and ignores `--migrate-assertions`. A table the search cannot resume around (`--resume`), a `--preview` run and a table whose assertions or name another action depends on stay pinned as well. A table's own config assertions never supply a fact a proof may rest on (declared facts come only from declared sources), and a table named as the supplier of a declared fact is never moved, so no move rests on the guard it removes.

`migrated_assertions` lists one entry per check: `model` and `path` of the removed table, the `check` (`kind` `uniqueKey` with `columns`, `nonNull` with `column`, or `rowConditions` with `condition`), `status` (`subsumed` or `migrated`), `target` (`kind` `config` or `standalone`, `model`, `path`), `why`, and `reproved`. Verification re-proves the rows of every moved check against the patched project, checks the patched config or the new files load and state each check, and proves each new standalone assertion returns the rows the original inline check would have failed on. `migrate_assertions` says whether the flag was in effect. The patch is a dry run like every other: `ProjectReduction::apply` (or `git apply` of the diff) writes the new files. `kumosql verify` applies the same check to any head: a table with inline assertions the head removed must have its checks running there, or it is reported as a missing `retained_assertion`.

**Facts.** A proof may rest on a declared key or NOT NULL column only when the admission policy authorizes declared facts (the CLI never does). `fact_dependencies` lists each declared fact with who supplies it (`supplied_by`: the running assertions whose mined fact states it, see [assertion facts](../../assertion-facts.md), or `declaration` alone) and `used_by_proofs`, the kept outputs whose proofs may rest on it (the prover records that declared facts were assumed, not which one, so every fact on a table the output reads counts). A fact that an assertion states, when no running assertion that states it stays (every one is dropped or disabled), is removed before the search (`stripped: true`, and a note): no move can rest on it, so a move that needs it is not made and the reduction proves without it.

When a table that another action's `dependencies` names is folded into a reader, the reader inherits the entry, so it still waits for the same assertions.

## How the patch is written

- A changed file keeps every `config`, `js`, `pre_operations` and `post_operations` block and every leading comment byte for byte; only its SQL is replaced. Tables are written with `ref()` as the project already writes them (`${ref("name")}`, or with the schema when the name is ambiguous), and `${...}` expressions are restored as they were.
- A new shared table is a file next to its first reader, with that reader's `database` and `schema`, the tags of every reader, and type `view` unless `--table-type table`. It is named after the CTE it replaces when there is one.
- Deleted actions, assertions and declarations are deleted files.
- The diff carries git's `new file mode` and `deleted file mode` lines, so `git apply` creates and deletes the files.

To move one repeated CTE into a shared model and change nothing else, use [Shared models](shared-models.md); project reduction finds shared tables as one of its steps.

## Under the hood

`reduce_project` works out the needed actions from the dependency graph, then hands their SQL to [`minimize_tables`](table-minimization.md) with the kept outputs protected, the actions kept as written passed as `fixed`, tables with config assertions as `checked`, `factor=True` and `lower_score_only=True` (a rewrite has to lower the score; equal-score rewrites would only churn the files). Masked `${...}` expressions become one token per distinct expression across the project, so the prover sees the same constant wherever the same expression is written.

Factoring finds a query that is written in at least two places (a derived table in `FROM` or `JOIN`, a top-level CTE, or a whole table), with the same canonical form (table aliases and column qualifiers do not matter) and output names, that stands on its own (it reads only tables and sources whose columns are known). It moves the query into a new table and replaces each copy with a read of it, or reuses an existing table that already returns it. The step is proved like any other.

## Eval

The [project-reduction eval](evals/project-reduction.md) converts every table-minimization case into a Dataform project with assertions, a project variable, incremental tables and `dependencies` mixed in, checks each patched project on DuckDB, and runs the open-source Dataform projects in `tests/fixtures/bq_corpora` (`python tools/reduction_bench.py`).

## Limits

- Greedy search, bounded by `--max-seconds`: a good answer, not always the smallest.
- Proofs are as sound as KumoSQL's prover, and steps it cannot prove are rejected and listed in `rejected_moves`. Known false proofs still open in the prover apply here too.
- The project is read the way KumoSQL's loader reads it: tables named in JavaScript outside `definitions/*.js` are not seen, and a `schema` set from a project variable resolves to the default dataset.
- Rewritten SQL is pretty-printed by sqlglot and tables may be qualified by their full name where the original used an alias.
