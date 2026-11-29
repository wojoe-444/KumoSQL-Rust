# Cost and change reports

Compare a base checkout with a proposed change and review which models, outputs, consumers, and costs could change.

```sh
kumosql change-report base/ head/ -o change.json
kumosql ci-check change.json --check-out check.json --comment-out comment.md --fail-on-unproven --exit-code
```

`change-report` accepts saved observed cost data with `--cost FILE`. Use `--explain-differences` to look for a narrower explanation of changed outputs. `ci-check` renders the report for CI and exits with code `3` when the configured gate fails and `--exit-code` is present. Have your CI system publish the generated comment if you want it posted to a pull request.

For a BigQuery estimate of one query, use `kumosql dry-run query.sql --project BILLING_PROJECT --json`. Add `--rewritten changed.sql` to compare planner schemas and estimates. A dry run checks how BigQuery plans a query. Use a proof or compare data when you need evidence about returned rows.

`compare-outputs compare` generates BigQuery SQL for two deployed model sets, while `compare-outputs summarize` consumes saved results. It can suggest audit columns to ignore when their checksums account for a difference. Review the proposed columns before using them. See the [command reference](../README.md#pipelines-and-change-reports) for table naming, filtering, and fingerprint options.
