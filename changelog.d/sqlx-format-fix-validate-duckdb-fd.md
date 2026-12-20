### Fixed

- **SQLX support in `sql-validate` and `sql-script`.** Static SQLX files now strip `config`/`js` blocks, validate `config` type and read-only `pre_operations`/`post_operations`, and mask literal `${ref(...)}`, `${resolve(...)}`, and `${self()}` references while continuing to refuse dynamic interpolations and non-read-only operations without echoing SQL or custom identifiers.
- **Inline/stdin `format` SQLX alignment.** Inline and stdin `format` now delegate to `format_with_diagnostics` with BOM/CRLF preservation and mixed line-ending normalization, retaining SQLX blocks and interpolations verbatim (including `${when(incremental(), ...)}` and `${self()}`).
- **`fix` file-mode `ST05` template guard.** `fix` on files now permits `ST05` to reorder pure literal relation references (`${ref(...)}`, `${resolve(...)}`, `${self()}`) with exact multiset equality while keeping strict ordered equality for SQLX blocks and non-relation expressions.
- **`simplify-fd` premise restoration.** `simplify-fd` now restores SQLX relation interpolations across `applied` (`location`, `detail`, `premises`), `declined` (`location`, `reason`), and `assumptions` so internal `__sqlx_` placeholders never leak into output.

### Changed

- **Expanded `translate-duckdb` BigQuery coverage and SQLX error reporting.** Added sound offline DuckDB translations for `CURRENT_DATE()`, `CURRENT_DATETIME` / `CURRENT_DATETIME()`, `CURRENT_TIMESTAMP()`, `DATE(...)`, `DATETIME(...)`, `TIMESTAMP(...)`, `DATE_ADD`/`DATE_SUB` with `INTERVAL`, and global `REGEXP_REPLACE(...)` (refusing timezone overloads and unsupported interval units). Checked `MAX_READONLY_QUERY_CHARS` against the extracted SQLX body (with a separate raw source safety cap), and forwarded sanitized standard BigQuery built-in function names in SQLX errors while continuing to redact custom UDFs.
