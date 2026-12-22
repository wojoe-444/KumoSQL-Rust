### New

- **`--congruence` and `--shared-choice` on project edits.** `minimize`, `reduce`, `verify`, `apply-plan` and `plan-refactor` take the flags `semantic-parity` already had, so a step can be proved by its changed subtrees. A proof that rests on `--shared-choice` is reported and never applied.
- **`query-containment --schema`.** The proof reads the column names and types of a schema file, as `prove` does.

### Fixed

- **`generated_header_lines` in `verify`, `apply-plan` and `plan-refactor`.** They read the `kumosql.yaml` key as `reduce` does, so a generated file whose marker is below the default 40 lines is no longer edited or removed.

### Changed

- **Rust API.** `Request::QueryContainment`, `Request::Minimize`, `MinimizeLimits`, `ReduceKeepArgs` and `kumosql_refactor::project_reduction::ReduceOptions` have new fields; code that builds one with a struct literal must name them.
