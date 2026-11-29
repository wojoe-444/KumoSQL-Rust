# Project refactoring

Start by naming the tables callers rely on. A proof for the chosen targets covers those targets and the stated assumptions. Use the [impact report](pipeline-analysis.md) to find other readers before changing or removing intermediates.

```sh
kumosql prove-tables p.d.old_orders p.d.new_orders --project path/to/project
kumosql refactor path/to/project --protect p.d.orders --editable p.d.order_stage
kumosql reduce-project path/to/project --keep p.d.orders --patch reduce.diff
```

| Task | Command |
| --- | --- |
| Fold explicitly chosen intermediates into a target | `consolidate-tables PROJECT TARGET TABLE...` |
| Find a low-complexity set of SQL definitions in a JSON case | `minimize-tables CASE.json` |
| Find repeated CTEs or propose extracting one as a shared Dataform model | `shared-model PROJECT [GROUP] --patch shared.diff` |
| Check incremental outputs against full refreshes on generated inputs | `incremental-report PROJECT --json` |
| Assess a full-refresh model for incremental execution | `incremental-report PROJECT --advise` |

Review any patch before applying it. `reduce-project --write` applies a reduction only after every kept output verifies. For reduction, `--max-seconds` controls the search and `--timeout-ms` limits each proof attempt. A timed-out proof leaves the proposed change unverified.

Use `equivalence suggest` to find candidate column matches and `equivalence add` to save reviewed mappings. An `equal` entry can be used as an assumption by a proof. `differs` and `missing` record other crosswalk evidence.

See the [refactoring command reference](../README.md#verified-refactors) for patch, scoping, and crosswalk options.
