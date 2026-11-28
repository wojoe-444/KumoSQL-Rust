# KumoSQL-Rust Architecture

KumoSQL-Rust is organized as a modular Cargo workspace (`members = ["crates/*"]`) mirroring the full feature surface of [wojoe-444/KumoSQL](https://github.com/wojoe-444/KumoSQL) in pure Rust.

## Crate Map & Dependency DAG

```
kumosql-core          Shared errors, NodeIdentity, safe paths, redaction, state.json
  ├── kumosql-bq      BigQuery REST API v2, ADC auth, dry-run, schema fetch, catalog & access cache
  └── kumosql-sql     BigQuery/GoogleSQL lexer, parser, AST, printer, formatter, complexity, SQLX, scripts
        ├── kumosql-types     GoogleSQL type inference, function signatures, pipe types, 8 BQ static checks, schema snapshots
        ├── kumosql-eval      Pure-Rust GoogleSQL reference evaluator (3-valued NULL, arrays/structs, windows, aggregates)
        ├── kumosql-prover    Canonicalizer, structural/algebraic/SMT prover, tie determinism, difference surface, lift_subqueries
        └── kumosql-pipeline  Dataform/SQL/Git loader, graph, column lineage, lineage filters, impact, coverage, project checks, boundary
              ├── kumosql-rewrite   Rewrite engine, cleanup rules, inline CTEs, verification pipeline, simplify, optimizer
              ├── kumosql-analysis  Table profiles, grain, roles, duplicates, overlaps, rollups, incremental, joinorder, data profile, reconcile
              └── kumosql-refactor  Costs, change reports, CI check, scopes, tags, catalogs, data sources, consolidate, refactor, shared models, minimizer, reduction
                    ├── kumosql-mcp   Stdio JSON-RPC 2.0 MCP server (14 analyst tools + profile resources, bounded answers)
                    ├── kumosql-ui    Axum local browser UI server + embedded static assets + local security boundary + smoke test
                    └── kumosql-cli   Unified `kumosql` CLI exposing all subcommands
```

## Engineering Invariants

- **Unknown over wrong**: Never fabricate a proof, type, grain, or `safe_to_delete = true`. Always surface explicit unknowns with reasons.
- **No silent network/warehouse calls**: BigQuery dry runs and queries are strictly opt-in with explicit project and byte-cap guardrails.
- **Zero C build dependencies**: Keep the workspace pure Rust so it compiles cleanly on `x86_64-pc-windows-gnu`, `windows-msvc`, Linux, and macOS.
- **Deterministic outputs**: Use `BTreeMap`/`IndexMap` and stable sorting so JSON reports, MCP responses, and diffs are reproducible.
- **Parallel-safe tests**: Every test uses `tempfile::TempDir` and isolated state paths — never mutate shared global files.
