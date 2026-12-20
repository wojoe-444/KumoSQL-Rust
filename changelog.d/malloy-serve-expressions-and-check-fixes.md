### Fixed

- **`check-malloy` ignores `f'...'` filter-literal prefixes.** `refs()` now skips `f`/`F` (and `R`) prefixes immediately preceding string literals—matching `r'...'` handling—so filters such as `status ~ f'paid%'` no longer report `f` as a missing column.
- **`kumosql serve` reports a clear conflict error for `--project` with `--target-sql`.** Passing both flags now returns a sanitized `bad_arguments` error naming `--project` and `--target-sql` (and suggesting `--models-root` for import anchoring) instead of a generic invalid-arguments message.

### New

- **Expanded Malloy serving compiler expression and `timezone:` support.** `malloy_serving` now compiles `timezone:` directives on sources, inline `extend` blocks, and queries (applying non-UTC timezones to naive `@YYYY-MM-DD HH:MM:SS` literals and typed `::date`/`::timestamp` casts while refusing casts with unknown operand types), `|` value and boolean alternations (`IN`, `COALESCE(NOT IN, TRUE)`, and `OR`), `~`/`!~` pattern matches (`LIKE`, raw `r'...'` regexes via `REGEXP_CONTAINS`, and `|` combinations), and `@YYYY-MM-DD` / `@YYYY-MM-DD HH:MM:SS` literals. Unsupported constructs such as `f'...'` filter literals now report specific reasons.
