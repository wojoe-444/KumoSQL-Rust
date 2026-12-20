### Fixed
- Harden prover `cannot_fail`/`is_constant`/`quote_path`, replace exponential recursive `LIKE` with O(n*m) iterative matching charged to the step budget, and enforce outer `deadline::expired()` in Z3 execution.
- Sanitize `clap::Error` structurally in the CLI using `Command::takes_sensitive_inline_input` so user-supplied SQL/tokens are never echoed on argument errors, and match `SqlxSectionKind::Config` case-insensitively in `sqlx_config::find_config`.
