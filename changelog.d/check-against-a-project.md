### New

- **Check a query against a project.** `check` and `types` take `--project DIR`: `ref()` names a table of the project, and its models give the columns, types, keys and partitioning. `--compiled`, `--schema-snapshot` and `--self-table` belong to it. `check` also takes `--assume-grain`, `--column-attributes`, `--docs`, `--malloy` and `--profiles`.
- **Joins that repeat rows, and cautions.** With `--facts` or `--project`, `check` finds joins that repeat rows and so make a `SUM` or `COUNT` too high. `cautions` lists ratios that are averaged or summed again and dates taken in the default time zone, `assumptions` lists what the answer rests on, and `--fail-on cautions` is a gate.
- **`snapshot-check --project DIR`** compares the deployed columns, types, partitioning and clustering of every table with the project. `--fail-on drift` and `--fail-on missing` are gates.
- **More project checks.** `project-checks` lists `loader_diagnostics`, `definition_conflicts`, `zones` and `scale`, and `time_zone_default` when you ask for it. It takes `--fail-on findings`, `--assume-grain`, `--column-attributes`, `--docs`, `--malloy` and `--profiles`.

### Changed

- `check` always prints `cautions`. A join that repeats rows is one of the `findings`, so it counts for `--fail-on findings`.
- `project-checks` refuses an unknown `--check` name and lists the names it knows. In the Rust API, `ParityCoreRequest::ProjectChecks` has `options`, which holds the compiled graph.

- `mcp call` refuses an `--assume-grain` whose table or column the project does not have.

### Fixed

- **Where a query cannot be parsed.** The error of `check`, `prove`, `ties`, `simplify-fd`, `sql-validate`, `difference` and the other commands that read a query gives the line and the column, and says which of two queries is meant. It still never quotes the query.
- `project-checks` names the numerator and the denominator of a ratio that is averaged or summed again.
