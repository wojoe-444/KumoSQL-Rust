### Fixed

- **`serve --equivalence` no longer refutes on a column-list difference alone.** When the runs and the target have different columns (such as an extra load timestamp on the target), the shared columns are compared and the unmatched ones listed on each side; equality there is reported as `proved_on_shared_columns`, not `proved`. A `refuted` comparison now always carries its counterexample.

### New

- **Check SQL in `serve` equivalence reports.** `equivalence.check_sql` is BigQuery SQL that compares the two results as bags, for you to run.
