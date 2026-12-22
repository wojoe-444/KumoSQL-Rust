### New

- **`model-costs`** reports what each table cost, from job history, in bytes, slot time or money. Every job counts once: for one table, or as `unattributed` with the reason.
- **`report-dependencies`** turns saved OpenMetadata responses into a file for `asset-index add --reports`, so the index knows which dashboards and pipelines read a table.
- **`advisor` in money.** `--usd-per-tb`, or `--compute editions` with `--usd-per-slot-hour`, reports costs and savings in place of bytes, and `--usd-per-gb-month` adds storage. If `kumosql.yaml` sets `cost_rates`, `advisor` now uses them.
- **`advisor` knows your schedules.** With `--workflows FILE`, tables that the same production schedules refresh are judged as refreshed together. `--changed-fraction` sets how much of a table an incremental run rebuilds.
- **`minimize --resume FILE`** continues a search that stopped, as `reduce --resume` does.
- **Malloy measures in the metric reports.** `metric-candidates` and `metrics consistency` take `--malloy DIR`.
- **`coverage --sample N`** lists impact reports to review. Give the counts back with `--verdicts`.

### Fixed

- **`advisor --sizes` prices incremental builds.** Its `incremental_fit` advice said that the size of a table was unknown when the sizes file named the table in full.
