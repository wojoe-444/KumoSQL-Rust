### New

- **Every command that proves with `--contracts` takes `--now`.** A contract with an `expires_at` was skipped by `optimize`, `query-containment`, `prove-backend`, `reduce` and ten others, and nothing said so. Their reports now list each contract that was not used, and why, in `unused_contracts`.
- `facts-propagate` says what each fact it derives states (`facts`), and `--without CONTRACT` lists the facts that are lost when you drop a contract.
- `contracts-admit` names the table, columns and label of each contract, and gives the reasons in words. A mistake in a contract file is reported with its place, such as `contracts[2].fact.columns`.
- `prove` lists in `skipped_joins` why a join stayed that a `column_agreement` contract could have removed.
- `prove-models` and `metric-proof` take `--views`, for views that the project reads and does not define.
- `asset-index add --schema` reads every schema format that the other commands read.

### Changed

- **The `schema` and `compiled` keys of `kumosql.yaml` reach every command that has the option.** Before, most commands ignored `schema`, among them `prove`, `lineage`, `reduce`, `verify`, `change-report` and `impact`, and `unused-columns`, `schedules` and `catalog check` ignored `compiled`. The option on the command line still wins, and `replay` still uses the schema of its record.
- A schema that describes none of the tables of a query no longer keeps `prove` and `query-containment` from finding a counterexample.
- `kumosql_api`: `RunOptions` has `contracts_now`, and `ParityCoreRequest::FactsPropagate` has `without`.

### Fixed

- `metrics consistency` reads the `usage` key of `kumosql.yaml`, as the docs said.
