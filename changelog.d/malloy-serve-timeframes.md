### New

- **`serve` compiles Malloy timeframes.** These constructs now compile to BigQuery SQL on DATE and TIMESTAMP values:
  - Truncation: `x.year`, `x.quarter`, `x.month`, `x.week` (weeks start on Sunday), `x.day`, and on timestamps `x.hour`, `x.minute` and `x.second`. An unnamed `group_by: x.month` is named `x`.
  - Extraction: `year(x)`, `month(x)`, `day_of_week(x)`, `day_of_year(x)` and the other units.
  - Offsets: `x + 7 days` and `x - 1 month`.
  - Interval measurement: `days(a to b)`, and `months(a to b)` between dates.
  - Ranges: `x ? y.month` (within that month) and `x ? a for 3 days`.

  Timestamps are truncated, extracted and moved by days or longer in the query `timezone:`. Column types come from `--schema`. A value of unknown type is refused with a reason that asks for a schema, and other unsupported forms are refused with a precise reason.
