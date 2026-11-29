# KumoSQL-Rust

KumoSQL is a library-only Rust workspace. Expose reusable operations through Rust APIs. Keep the `kumosql` package usable as a crates.io dependency from an independent Cargo project.

## Privacy and security

- Keep KumoSQL free of telemetry, usage tracking, crash reporting, and callbacks to the maintainers. Do not introduce a central KumoSQL service.
- Run local SQL analysis on the caller's machine. Preserve caller-controlled local processing, file operations, logs, and caches. Document material local side effects.
- Keep external connections deliberate. Callers may configure and explicitly use their own BigQuery project or select a Git remote. Document where data goes and keep the default `kumosql` feature set free of the built-in HTTPS transport.
- Keep credentials and sensitive SQL or data out of diagnostics. Preserve existing read-only, billing, and file-write safeguards around the operations they protect.
