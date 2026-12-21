### New

- **`serve` compiles more Malloy.** The following constructs now compile to BigQuery SQL:
  - `pick` without `else`, and the applied pick `x ? pick ... when ...`.
  - The `?` apply operator with alternations, partial comparisons (`x ? > 5 & < 10`) and ranges (`x ? 1 to 10`).
  - `now` and its casts (`now::date`).
  - Temporal filter literals on DATE and TIMESTAMP values, such as `x ~ f'last 7 days'`, `f'this month'`, `f'2024'` and `f'before today'`.
  - Aggregates over `join_many` and `join_cross` fan-out. They follow Malloy's aggregate locality and use the keyed (symmetric) form on the grain's `primary_key` when the joins repeat its rows.

  Unsupported forms are refused with a precise reason. The report lists the clock and keyed-form assumptions.

### Changed

- **`serve` compiles cross-join aggregates instead of refusing them.** Sums, averages and row counts across a join now compile at Malloy's grain. Examples are `j.x.sum()` through a `join_one` and `j.count()`. Before, these runs were reported `unknown`. `sum(j.x)` across a `join_many` is refused with Malloy's own error.
