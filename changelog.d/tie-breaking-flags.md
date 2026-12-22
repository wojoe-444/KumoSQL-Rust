### New

- **`--same-tie-breaking` and `--congruence` on every command that proves an edit.** `rewrite`, `minimize`, `reduce`, `verify`, `apply-plan`, `plan-refactor` and `consolidate` take both. A `ROW_NUMBER()` with ties that an edit left as it was no longer blocks the proof under `--same-tie-breaking` or `--admit execution`, and the premise is listed in `assumptions`. A proof that fails for want of it returns `tie_check_sql`, a query counting the tied groups. A changed window is not admitted by it.
