### Fixed

- **Usage ingestion (`kumosql usage`):** `jobs[].tables` entries (both string arrays and `{table, columns, role}` objects) are now read instead of dropped as `no_tables`, explicit `write` roles are excluded so writers are not counted as readers, job rows fall back to `name` when no principal/job name key is present, `dashboards` wrapper arrays are recognized as dashboard consumers, and table-usage JSON wrapper errors list all accepted wrapper keys.
- **`reduce` deadline enforcement and schema case matching:** `max_seconds` is now threaded into in-flight proof calls as a remaining wall-clock deadline so searches stop promptly (without caching deadline-truncated timeouts), and uppercase/mixed-case schema snapshot entries for project models are excluded from external sources so they do not trigger false `ambiguous_names` clashes.
- **`change-report` redaction and constant-false filter classification:** `class_evidence.predicate_changes` now redacts literals as `?` and subquery/backticked table names as `redacted_table`, and unproven edits that add or toggle an obviously constant-false `WHERE` predicate (such as `(1 = 0) AND ...` or `FALSE AND ...`) are classified as `behavior_change`.
- **`consolidate` diagnostics:** consolidation failures now surface stable, sanitized error codes (`unresolved_target`, `unresolved_table`, `unreferenced_table`, `still_read_outside`, `unsupported_model_kind`, `opaque_query`, `has_operations`, `unsupported_query_shape`, `rewrite_failed`) without echoing raw SQL or private identifiers.
- **`apply-plan` / `verify` normalization:** kept models and their upstream dependencies compare parsed SQL statements (ignoring comments, whitespace, and keyword case) instead of raw text, so comment-only or whitespace-only edits do not falsely produce `unknown`.

### New

- **`kumosql model-reuse --query-file / --model-file`:** read large query or model SQL from local UTF-8 files (bounded and mutually exclusive with positional SQL for that side) without hitting OS command-line length limits or echoing SQL in errors.
