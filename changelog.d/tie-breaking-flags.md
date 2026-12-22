### New

- **`--same-tie-breaking` on every command that proves an edit, and `rewrite --congruence`.** `rewrite`, `minimize`, `reduce`, `verify`, `apply-plan`, `plan-refactor` and `consolidate` take `--same-tie-breaking`. A `ROW_NUMBER()` with ties that an edit left as it was no longer blocks the proof under it or `--admit execution`, and the premise is listed in `assumptions`. A proof that fails for want of it returns `tie_check_sql`, a query counting the tied groups. A changed window is not admitted by it.
- **Rust API.** `Request::Rewrite`, `Request::Minimize`, `Request::Consolidate`, `ReduceKeepArgs`, `MinimizeLimits`, `IncrementalOptions` and the engine option structs have new fields; code that builds one with a struct literal must name them.
