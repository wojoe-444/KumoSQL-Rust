### New

- Added wrapper-aware stand-in discovery in `kumosql_analysis::stand_in_discovery` (`detect_thin_wrappers`, `WrapperInfo`, `WrapperEvidence`), discovering thin/filtered SQLX wrappers (`ModelKind::Table`, `View`, `Incremental`) against their underlying external roots and sibling wrappers while keeping root-vs-root discovery and proof soundness unchanged.
- Added `kumosql_analysis::model_overlap` (`discover_model_overlaps`) and integrated it into `suggest-tests` as the `model_overlap` collector and `model_overlap_candidate` recommendation kind (strictly unverified hypotheses with `evidence.hypothesis: true`, read-only `check_sql`, and schema-backed `reconcile_sql` / key checks in `extra_checks`).
- Updated `kumosql/suggest-tests/v1`, `kumosql/plan-refactor/v1`, `kumosql/suggest-tests-request/v1`, CLI help text, MCP `suggest_tests`, Python bindings docstrings, and documentation to expose full parity across all surfaces.
