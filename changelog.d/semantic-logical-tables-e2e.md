### New

- **`semantic.logical_tables` config key and `--logical-tables` flag.** Declare files or directories of logical table mappings (`{source, table}` semantic source documents or `{name: table}` mappings) once in `kumosql.yaml` under `semantic.logical_tables`. `check_fd_contracts`, `check_stand_ins`, `reduce`, `verify`, `apply-plan`, and `plan-refactor` resolve semantic source names in contracts through `semantic.logical_tables` by default (explicit `--logical-tables` / `logical_tables=` / `logical_tables_text=` arguments replace the configured list). Python bindings add `logical_tables=` to `verify`, `apply_plan`, and `plan_refactor`.
- **End-to-end semantic repository test suite.** Added a synthetic Dataform + Malloy fixture (`crates/kumosql-cli/tests/fixtures/semantic_e2e/`) and integration tests covering `malloy`, `check-malloy`, `serve`, `cube-plan`, `check_fd_contracts`, `check_stand_ins`, `semantic_coverage`, and `plan-refactor --max-seconds` across CLI, `kumosql mcp call`, and Python bindings, documented in `docs/semantic-e2e.md`.

### Fixed

- **Deployed-name matching with Dataform naming settings.** `check-malloy`, `semantic_coverage`, and `check_fd_contracts` pick tie-breaker lookup now resolve deployed table names written before Dataform naming settings (`datasetSuffix`, `namePrefix`) against the project's models and unique keys.
- **`plan-refactor` positional `project_dir` config default.** `kumosql config` / `config_args` now determines the last required positional argument in definition order so `project_dir` defaults apply to `plan-refactor` while keeping `mcp call PROJECT_DIR TOOL` required.
- **MCP config error allowlist.** Preserved the error message when a configured `semantic.logical_tables` path does not exist instead of redacting it.
