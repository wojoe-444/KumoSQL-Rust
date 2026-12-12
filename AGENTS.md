# KumoSQL-Rust

KumoSQL is a library-first Rust workspace. Expose reusable operations through Rust APIs and keep every analysis in a library crate. `kumosql-cli` is the one executable: a thin, offline JSON front end over the library APIs. `bindings/python` is a thin PyO3 wrapper over the same `kumosql_cli` functions (its own Cargo workspace; bump its `Cargo.toml` version with the workspace version). Keep the `kumosql` package library-only and usable as a crates.io dependency from an independent Cargo project.

## Privacy and security

- Keep KumoSQL free of telemetry, usage tracking, crash reporting, and callbacks to the maintainers. Do not introduce a central KumoSQL service.
- Run local SQL analysis on the caller's machine. Preserve caller-controlled local processing, file operations, logs, and caches. Document material local side effects.
- Keep external connections deliberate. Callers may configure and explicitly use their own BigQuery project or select a Git remote. Document where data goes and keep the default `kumosql` feature set free of the built-in HTTPS transport.
- Keep credentials and sensitive SQL or data out of diagnostics. Preserve existing read-only, billing, and file-write safeguards around the operations they protect.

## Before pushing

Check both workspaces with `cargo metadata --locked --format-version 1` and
`cargo metadata --locked --format-version 1 --manifest-path bindings/python/Cargo.toml`.
Cargo may fetch missing dependencies into its local cache. To run these checks on
pushes of the checked-out commit, use `git config --local core.hooksPath .githooks`
if you have no other hooks configured. Undo with `git config --local --unset core.hooksPath`.
