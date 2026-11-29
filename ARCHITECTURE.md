# KumoSQL-Rust Architecture

KumoSQL-Rust is a modular Cargo workspace for BigQuery and Dataform analysis. The crate map describes the current implementation. [Python KumoSQL](https://github.com/wojoe-444/KumoSQL) is the reference for behavior shared by the two implementations.

## Python Reference

The port audit uses [Python KumoSQL at `6ab36e9a`](https://github.com/wojoe-444/KumoSQL/tree/6ab36e9ae414f5a9bdc67a2a4be4c9569ddd3b29). The Rust command help and crate tests describe the implemented behavior.

The Rust workspace tests exercise the CLI, the MCP tools on the same 106-model Dataform project used by Python, and the browser server smoke test. The shared prover canary checks 49 pairs that the pinned Python version proves and four negative controls. Run `cargo test -p kumosql-prover --test prover_canary -- --nocapture` to see which pairs Rust proves. Rust proved 27 pairs at `1a703fd`. It now proves 37 with BigQuery parsing and 43 with the optional syntax enabled. The four negative controls stay unproven in both modes.

`KUMOSQL_TEST_BROWSER=1` enables the real-browser tests on machines with a working Chromium-based browser. Windows MSVC CI runs those tests. Every CI platform runs the offline smoke tests.

`prove-sql-equivalent` and `prove-sql-smt` accept `--extended-syntax`. It translates supported Spark and Calcite forms, including semi and anti joins with unambiguous predicates, `VALUES` tables, `SUBSTRING ... FROM ... FOR`, and `$` at the start of or inside identifiers. The six shared pairs that remain unknown depend on dialect-specific numeric, date, or grouping semantics. Rust applies BigQuery semantics and uses a different proof engine from Python's Z3 prover.

`prove-sql-sqlsolver --backend z3` invokes the optional Z3 executable selected by `KUMOSQL_Z3` or `PATH`. It supports single `SELECT` queries over paired base tables and inner joins, with NULL-aware integer, Boolean, and string expressions. The solver checks row selection, projected values, and integer overflow. Queries outside this fragment, unavailable runtimes, and inconclusive solver results report `not_proven`.

`prove-sql-smt --exact-arithmetic` normalizes supported `+`, `-` and `*` expressions under stated rounding and overflow assumptions. It preserves numeric type promotion and NULL propagation and excludes visibly floating-point operands. `--timeout-ms` sets a cooperative wall-clock deadline across proof and difference searches. The default is 5000 ms. An undecided run that reaches the deadline reports `unknown` with `timed_out`. A counterexample already checked against both queries remains valid.

`prove-tables`, `consolidate-tables` and `reduce-project` accept `--timeout-ms` (default 5000). Each proof attempt gets its own deadline. `reduce-project --max-seconds` governs the overall search. A timed-out proof reports `timed_out: true` and cannot authorize a change.

## Crate Map

```
kumosql-core          Shared errors, NodeIdentity, safe paths, redaction, state.json (write guard, KUMOSQL_HOME)
  ├── kumosql-bq      BigQuery REST API v2, ADC auth, dry run (statement type, bytes accuracy), schema fetch, catalog & access cache
  └── kumosql-sql     BigQuery/GoogleSQL lexer, parser, AST, printer, formatter, complexity, SQLX, scripts, read-only validation
        ├── kumosql-types     GoogleSQL type inference, function signatures, pipe types, 9 BQ static checks (partition pruning), ratio check, schema snapshots
        ├── kumosql-eval      Pure-Rust GoogleSQL reference evaluator (3-valued NULL, arrays/structs, windows, aggregates)
        ├── kumosql-duckdb    The one contained, read-only DuckDB backend (optional `duckdb` CLI at runtime, no C build): GoogleSQL translated for DuckDB, typed rows
        ├── kumosql-prover    Canonicalizer, structural/algebraic/SMT prover, tie determinism, difference surface, lift_subqueries
        └── kumosql-pipeline  Dataform/SQL/Git loader, graph, column lineage and per-hop logic, job SQL, opaque views, impact, coverage,
              │               project checks, boundary, sqlx_config edits, Malloy reader and check, definition conflicts, workflow configs
              ├── kumosql-rewrite   Rewrite engine, cleanup rules, inline CTEs, verification pipeline, simplify, optimizer
              ├── kumosql-analysis  Table profiles, grain, roles, duplicates, overlaps, rollups, incremental, data profile, reconcile,
              │                     join profiles, key_check, equivalences + crosswalk, audit columns, fingerprints, join ordering
              └── kumosql-refactor  Costs, change reports, CI check, scopes, tags, catalogs, data sources, consolidate, refactor, shared models,
                    │               minimizer, reduction, pipeline_equivalence (equivalence list/add/remove/suggest), incremental_fit
                    ├── kumosql-assets  Tableau workbooks (view, find, verified patches), notebook timelines, the local asset index
                    │                   (ingest, writers/readers/freshness/owner/where_defined/references), rename plan/apply/check
                    ├── kumosql-mcp     Stdio JSON-RPC 2.0 MCP server: 24 bounded analyst tools + profile resources (Inputs: job SQL,
                    │                   asset index, principals, rules, reconcile results)
                    ├── kumosql-ui      Axum local browser UI server + embedded static assets + local security boundary + smoke test
                    └── kumosql-cli     The unified `kumosql` binary over every crate above
```

## Dependency DAG

Each crate depends only on crates above it; there are no cycles. The edges, from each crate's `Cargo.toml`:

| Crate | Depends on |
| --- | --- |
| `kumosql-core` | (none) |
| `kumosql-bq` | core |
| `kumosql-sql` | core |
| `kumosql-types` | core, sql, bq |
| `kumosql-eval` | core, sql |
| `kumosql-duckdb` | sql |
| `kumosql-prover` | core, sql |
| `kumosql-pipeline` | core, sql, bq, types |
| `kumosql-rewrite` | sql, prover, eval, bq, pipeline |
| `kumosql-analysis` | core, sql, pipeline, prover, eval, duckdb, bq |
| `kumosql-refactor` | core, sql, prover, pipeline, rewrite, analysis, bq |
| `kumosql-assets` | core, sql, pipeline, refactor |
| `kumosql-mcp` | core, sql, types, prover, pipeline, analysis, duckdb, rewrite, assets, bq |
| `kumosql-ui` | core, sql, prover, pipeline, rewrite, analysis, refactor, bq |
| `kumosql` (in `crates/kumosql-cli`) | core, sql, types, eval, duckdb, prover, pipeline, rewrite, analysis, refactor, assets, mcp, ui, bq (with `reqwest-transport`) |

In build order: `core` → `bq`, `sql` → `types`, `eval`, `duckdb`, `prover` → `pipeline` → `rewrite` →
`analysis` → `refactor` → `assets`, `ui` → `mcp` → `cli`.

## The `kumosql` binary

The `kumosql` package is a thin layer: each subcommand reads its inputs, calls the library and prints the result.

| Module | Commands | Libraries |
| --- | --- | --- |
| `sql` | `lift-subqueries`, `prove-sql-equivalent`, `prove-sql-smt`, `rewrite-sql`, `evidence-summary`, `dry-run`, `eval` | prover, rewrite, bq, eval |
| `sqlsolver` | `prove-sql-sqlsolver` | prover, optional SQLSolver JAR or `z3` executable at runtime |
| `pipeline` | `pipeline-report` (`--job-sql`, `--boundary`, `--fetch-schema`, exact and near-duplicate SELECTs), `compare-outputs` (audit-column suggestions), `incremental-report` (`--advise`), `change-report`, `ci-check`, `scopes` | pipeline, analysis, refactor |
| `refactor` | `prove-tables`, `consolidate-tables`, `equivalence` (`suggest`), `refactor`, `minimize-tables`, `reduce-project`, `shared-model` | refactor, analysis |
| `data` | `profile-table`, `reconcile`, `rules`, `key-check`; each also runs on a DuckDB database file with `--duckdb PATH` (offline, read-only, through the optional DuckDB CLI) | analysis (`DuckDbExecutor`), mcp (warehouse) |
| `query_runner` | `q run` / `query run`, one read-only query with an ASCII JSON summary and its own exit codes. `--duckdb PATH` uses the optional DuckDB CLI on a local database file, through the shared `kumosql-duckdb` backend. | sql, types, duckdb, bq, eval, analysis |
| `assets` | `workbook`, `notebook`, `assets`, `rename-asset` | assets |
| `project_tools` | `sqlx-config`, `check-malloy`, `definition-conflicts` | pipeline, mcp (project evidence), analysis |
| `servers` | `mcp`, `profile-mcp`, `ui`, `smoke` | mcp, ui |
| `workflow` | `workflow-configs` | pipeline, bq |

The binary never depends on `tokio` directly: the UI and smoke commands call `kumosql_ui::run` /
`kumosql_ui::smoke::run`, which bring their own runtime with the features that are safe on
`x86_64-pc-windows-gnu`.

## Engineering Invariants

- **Unknown over wrong**: Never fabricate a proof, type, grain, or `safe_to_delete = true`. Always surface explicit unknowns with reasons.
- **No silent network/warehouse calls**: BigQuery dry runs and queries are strictly opt-in with explicit project and byte-cap guardrails (`q run` dry-runs first and passes `maximumBytesBilled`).
- **Previews before writes**: every command that can edit a project (`reduce-project`, `sqlx-config edit`, `rename-asset`, `workbook patch`) previews by default and writes only on an explicit flag, checking each file's hash first.
- **Zero C build dependencies**: Keep the workspace pure Rust so it compiles on `x86_64-pc-windows-gnu`, `windows-msvc`, Linux, and macOS. `q run --duckdb`, the data commands' `--duckdb` and the MCP tools' `duckdb=` translate supported SQL and run it through one shared (`kumosql-duckdb`) read-only DuckDB subprocess with a time limit and external access disabled.
- **Deterministic outputs**: Use `BTreeMap`/`IndexMap` and stable sorting so JSON reports, MCP responses, and diffs are reproducible.
- **Console-safe text**: `--help` is ASCII everywhere and `q run`'s summary line is ASCII JSON, so both read the same in every console code page.
- **Parallel-safe tests**: Every test uses `tempfile::TempDir` and isolated state paths (`KUMOSQL_HOME`) — never mutate shared global files.
