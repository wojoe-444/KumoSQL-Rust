### New

- **Three commands say what a saved job history means for a project.** `kumosql table-usage` counts how readers use each table and column. `kumosql workload` reports how often each table is built and read, and the queries that cost the most. `kumosql measured-savings` compares the cost per day before and after each deployed change, and scores the predictions. See [job history reports](docs/cli.md#job-history-reports).
- **`kumosql asof-check` says whether an as-of join can match several periods.** It prints the overlap check to run, and draws a conclusion only from a recorded passing run. See [as-of joins](docs/cli.md#as-of-joins).
