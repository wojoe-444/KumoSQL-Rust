### New

- **Execution admission for stable-per-query calls.** `minimize`, `reduce`, `verify` and `apply-plan` take `--admit CATEGORIES` (`universal`, `data`, `execution`; Rust `MinimizeOptions::admit_execution`, `ReduceOptions::admit_execution`, `ReduceKeepArgs::admit`; Python `admit=`). With `execution` admitted, models that call `CURRENT_DATE`, `CURRENT_DATETIME`, `CURRENT_TIME`, `CURRENT_TIMESTAMP`, `SESSION_USER` or `CURRENT_USER` can be moved, composed, factored and proved by `apply-plan`, and each proof, move and final check lists the new typed `execution` assumption `stable_query`. By default such proofs are refused with a reason that names `stable_query` and `--admit execution`.

### Changed

- **Volatility is read from the parsed query.** The minimizer and `reduce` no longer pin a table because a column, alias, string or comment spells `rand`, `current_date`, `uuid` or `tablesample`. `ARRAY_AGG` and `STRING_AGG` whose `ORDER BY` decides the result move like any other query. Per-row volatile calls, sampling, `ANY_VALUE`, unordered `ARRAY_AGG`/`STRING_AGG`, `APPROX_*`, `AI.*`, `KEYS.*`, `AEAD.ENCRYPT` and `@@` system variables stay refused under every admission.
