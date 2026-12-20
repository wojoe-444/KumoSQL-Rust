### Fixed
- Allow wide self-generated read-only SQL in `fingerprint-sql` and `reconcile-sql` via a dedicated 500,000-character bound (`validate_generated_readonly_query`) while keeping the 20,000-character cap on untrusted user SQL and full single-statement read-only AST validation.
- In `fingerprint-sql --project`, skip individual tables whose generated SQL still fails validation with a per-table diagnostic (`query_too_long` or `generated_sql_invalid`) instead of aborting the whole project.
- Preserve sanitized structural error details in `reconcile-sql` (including a distinct message when `--left` and `--right` name the same table and length-limit details) without echoing private SQL or values.
- Accept omitted or empty `entity` on `business-checks` `period_calendar` requests (`coverage`, `freshness`, and single-series rules) and align serde, JSON Schema, and docs.
- Add deterministic tie-breaking to generated sample SQL in `reconcile` and `join_sql` so `kumosql check` reports zero tie findings on `reconcile-sql --include-samples` and `key-check-sql --split --include-samples`.
