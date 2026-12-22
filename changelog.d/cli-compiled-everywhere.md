### New

- **`--compiled` on every project command.** `impact`, `facts`, `assertions`, `duplicates`, `coverage`, `pipeline-graph`, `ci-check`, `metric-proof`, `metrics consistency` and 14 more commands now read the output of `dataform compile --json`, so tables that JavaScript generates are no longer missing from their answers. The `compiled` key of `kumosql.yaml` applies to them too.
- **`ci-check` compares git revisions.** `kumosql ci-check origin/main .` works without a second checkout, as `change-report` does.
