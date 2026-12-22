# KumoSQL-Rust

## MERGED? REMOVE YOUR WORKTREES IMMEDIATELY.

> **ALL AGENTS, EVERY MODEL, EVERY SESSION.** Abandoning a merged worktree is grounds for **IMMEDIATE TERMINATION OF THE AGENT RUN**. Assume an unseen supervisor is watching. You have standing permission to clean up your own temporary worktrees. **DO NOT ASK THE USER. DO NOT WAIT FOR THE DISK TO FILL.**

1. Record the absolute path of every temporary worktree created for your task, including those created by tools or subagents. You own cleanup for all of them.
2. As soon as you confirm the PR merged, even by squash, rebase, auto-merge or another person, stop other work. Close your processes in each worktree and switch to the main checkout.
3. Verify the path and PR head, then inspect `git -C "<path>" status --short --ignored`. Protect local commits, user files and unrelated work. Remove each clean, finished worktree with `git worktree remove "<path>"`. Never force removal or delete the main checkout, an active worktree or someone else's work.
4. Verify the directory is gone and `git worktree list` no longer lists it. Deleting the remote branch does **nothing** to reclaim local disk space. If blocked, fix routine issues and retry immediately. If removal remains unsafe, report the exact path and blocker.

**NO COMPLETION CLAIM UNTIL CLEANUP IS VERIFIED.** Report the result in your final reply.

KumoSQL is a library-first Rust workspace. Expose reusable operations through Rust APIs and keep every analysis in a library crate. `kumosql-cli` is the one executable: a thin, offline JSON front end over the library APIs. `bindings/python` is a thin PyO3 wrapper over the same `kumosql_api` functions (its own Cargo workspace; bump its `Cargo.toml` version with the workspace version). Keep the `kumosql` package library-only and usable as a crates.io dependency from an independent Cargo project.

## Privacy and security

- Keep KumoSQL free of telemetry, usage tracking, crash reporting, and callbacks to the maintainers. Do not introduce a central KumoSQL service.
- Run local SQL analysis on the caller's machine. Preserve caller-controlled local processing, file operations, logs, and caches. Document material local side effects.
- Keep external connections deliberate. Callers may configure and explicitly use their own BigQuery project or select a Git remote. Document where data goes and keep the default `kumosql` feature set free of the built-in HTTPS transport.
- Keep credentials and sensitive SQL or data out of diagnostics. Preserve existing read-only, billing, and file-write safeguards around the operations they protect.

## End-to-End Wiring

No feature, option or fix is complete until it is wired through `kumosql-api` and `kumosql-cli` (and `kumosql-mcp` where applicable) for **every** command that shares the underlying engine. A change that only a library caller can reach is unfinished. [docs/command-map.md](docs/command-map.md) lists each command with its API function and library module; use it to find the siblings.

- Verify with a `kumosql-cli` integration test (`crates/kumosql-cli/tests/integration/`) that invokes the actual CLI command or commands. A `--lib` unit test that calls a Rust struct directly is not enough.
- Build engine option structs field by field at the API boundary, without `..Default::default()`, so a new field is a compile error until it is wired.

## Local testing

Pull request CI runs library unit tests and the `kumosql-cli` and `kumosql-api` integration tests, not the other crates' integration tests, so test locally before pushing. For each crate you touched, run its unit tests (`--lib`) **and** its integration tests (`--tests`), then the `kumosql-cli` integration test for the commands you changed:

```sh
cargo test --locked -p kumosql-api --lib --tests
cargo test --locked -p kumosql-cli --test integration command_map
```

The first line tests one touched crate; repeat it for the others. The second runs one module of the CLI integration tests; replace `command_map` with the module that covers your command, or drop the name to run them all.

`--lib --tests` runs no doctests. On Windows, do not run `kumosql-refactor` doctests (so no plain `cargo test -p kumosql-refactor`): with the `lld` linker setup in [docs/dev-speed.md](docs/dev-speed.md) they fail to link (`unknown argument: -flavor`). Nightly CI covers them.

## Keeping worktrees small

The root `Cargo.toml` sets `[profile.dev] debug = 0` (matching CI). In short-lived agent worktrees,
prefer `CARGO_INCREMENTAL=0` and run targeted crate commands (see [Local testing](#local-testing))
instead of `--workspace --all-features`; let CI run the full workspace matrix. For host-level
build acceleration (`sccache`, `cargo-nextest`, fast linkers, and local `PYO3_PYTHON`), see
[docs/dev-speed.md](docs/dev-speed.md) (keep machine-specific settings in `~/.cargo/config.toml`,
never in a repository `.cargo/config.toml`).

## Changelog fragments

For user-visible changes, add a fragment file under `changelog.d/<slug>.md` instead of editing
`CHANGELOG.md` directly on feature pull requests (see `changelog.d/README.md`). Validate with
`python3 scripts/assemble-changelog.py --check`. Fragments are folded into `CHANGELOG.md` at
release time with `python3 scripts/assemble-changelog.py --release <version>`.

## Before pushing

Check both workspaces with `cargo metadata --locked --format-version 1` and
`cargo metadata --locked --format-version 1 --manifest-path bindings/python/Cargo.toml`.
Cargo may fetch missing dependencies into its local cache. To run these checks on
pushes of the checked-out commit, use `git config --local core.hooksPath .githooks`
if you have no other hooks configured. Undo with `git config --local --unset core.hooksPath`.
