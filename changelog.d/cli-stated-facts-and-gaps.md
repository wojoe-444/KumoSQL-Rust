### New

- **`incremental` takes the facts you know about its sources.** `--assume-grain`, `--event-time` and `--ignore-column` stop it from reporting a divergence on rows that cannot occur. The report lists them as `assumptions`.
- **`project-checks --check query_rules` runs the static rules of `check` over every model.**

### Fixed

- **Reports say which `--usage` rows they could not read.** They dropped them silently. `usage_rows_skipped` now counts them by reason, and a reader whose frequency is not a number is kept, so `reduce` keeps its table.
- **`advisor` and `shared-models` say which schedules they could not use.** `unresolved_schedules` names the tables or releases that did not match.
- **A `--sizes` file of another shape is refused.** `advisor`, `table-profile`, `overlap` and `rollups` ignored it. Numbers written as text, as BigQuery exports them, are now read.
- **`fingerprint-sql` compares the columns that only one side has.** `compare-outputs` reported such tables as equal.
