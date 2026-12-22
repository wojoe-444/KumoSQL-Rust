# KumoSQL-Rust architecture

The `kumosql` package re-exports focused library crates under one namespace. The workspace keeps the implementation of each operation in its owning crate.

| Public module | Crate | Responsibilities |
| --- | --- | --- |
| `core` | `kumosql-core` | Shared errors, identities, paths, redaction, and local state |
| `sql` | `kumosql-sql` | GoogleSQL parsing, formatting, SQLX, scripts, and read-only validation |
| `types` | `kumosql-types` | Type inference, built-in signatures, static checks, and schema snapshots |
| `eval` | `kumosql-eval` | In-memory reference evaluator for GoogleSQL |
| `facts` | `kumosql-facts` | Scoped facts, stable fact identity, derivation graph, and explanations; no project, SQL, or warehouse dependencies |
| `checks` | `kumosql-checks` | Zero-row BigQuery violation SQL, standalone check scripts and Dataform assertion text generated from facts, plus relational checks (join match counts, disjoint keys); depends only on `kumosql-facts` and never executes anything |
| `contracts` | `kumosql-contracts` | Standalone contract manifest (`kumosql/contracts/v1`), Rust builders, and the bridge that gives the prover only the facts a selection policy admits |
| `duckdb` | `kumosql-duckdb` | Read-only DuckDB execution through an installed local program |
| `prover` | `kumosql-prover` | Equivalence, counterexamples, canonicalization, and optional external solvers |
| `pipeline` | `kumosql-pipeline` | Dataform/SQL loading, lineage, job SQL, boundaries, impact, and project checks |
| `rewrite` | `kumosql-rewrite` | Verified rewrite and optimization rules |
| `analysis` | `kumosql-analysis` | Profiles, keys, reconciliation, duplicates, fingerprints, and join ordering |
| `refactor` | `kumosql-refactor` | Safe refactors, cost and change reports, scopes, and reduction |
| `assets` | `kumosql-assets` | Workbook and notebook inspection, asset indexing, and rename planning |
| `bq` | `kumosql-bq` | Authentication, dry runs, bounded queries, catalog, and schema access |
| `mcp` | `kumosql-mcp` | Optional JSON-RPC protocol and bounded analyst tools over caller-provided streams |

Three crates sit outside the `kumosql` namespace:

| Crate | Responsibilities |
| --- | --- |
| `kumosql-api` | Typed offline requests, reports and versioned JSON Schemas shared by native applications, the CLI and Python. See [embedding](docs/embedding.md). |
| `kumosql-cli` | The `kumosql` executable parses arguments and prints reports. Its library re-exports the shared API for compatibility. See the [CLI guide](docs/cli.md). |
| `kumosql-python` (`bindings/python`) | The `kumosql` Python package: a thin PyO3 wrapper that runs `kumosql_api::run` and returns each document as a dict, identical to the binary's output. It is its own Cargo workspace with its own `Cargo.lock`, excluded from the root workspace so root builds need no Python. It is not published to crates.io. Its version must equal the workspace version. See the [Python guide](docs/python.md). |
| `kumosql-googlesql-fixtures` | Development-only test support, never published (`publish = false`) and never a dependency of a shipped crate: the reader, recovered manifest, historical splits and inventory for the pinned GoogleSQL compliance fixtures that the type, evaluator and translation scorers share. It reads an explicit local checkout and makes no network connection. See [its README](crates/kumosql-googlesql-fixtures/README.md). |
| `kumosql-regression-bench` | Development-only test support, never published (`publish = false`) and never a dependency of a shipped crate: an offline regression benchmark over small pinned samples of public Dataform projects, BigQuery SQL, SQLite SQLLogicTest queries, BigQuery edge cases and BigQuery Utils UDF tests, with provenance, independent expectations, an adjudication ledger and replay by case ID. Extended runs read explicit local inputs; it makes no network connection. See [its README](crates/kumosql-regression-bench/README.md). |

The `bigquery` feature enables the built-in HTTPS transport. Core SQL and local project operations need no transport. The `mcp` feature enables the protocol API. Each other module of the `kumosql` facade has a feature of its own name; the default `local` feature turns them all on, and the [feature profiles](docs/feature-profiles.md) (`parser`, `formatter`, `proof`, `dataform`, `lineage`, `rewrite`) build less. `examples/profiles` holds one small, unpublished consumer application per profile. Each workspace dependency has a version, so Cargo resolves the published crates from the registry for external consumers.

## Engineering invariants

- Prefer an explicit unknown to an unsupported proof, type, grain, or safety claim.
- An unproven or unknown result is not a dead end. Emit any partial edit that can be computed, marked unproven, name the exact blocker, and give the check query or flag that settles it. Never stop at "unknown" or "unsupported".
- Keep analysis local and telemetry-free. Network and subprocess integrations run through operations the caller chooses.
- Keep project edit planning and application separate. Preserve existing write guards and change checks.
- Preserve deterministic results and confine test files and state to temporary directories.

## Python reference

The port audit uses [Python KumoSQL at `6ab36e9a`](https://github.com/wojoe-444/KumoSQL/tree/6ab36e9ae414f5a9bdc67a2a4be4c9569ddd3b29). The Rust workspace tests exercise the MCP tools on the same 106-model Dataform fixture used by Python.

The shared prover canary covers 49 pairs proved by the pinned Python implementation and four negative controls. The Rust baseline proves 37 pairs with GoogleSQL parsing and 43 with optional extended syntax enabled. The four negative controls remain unproven in both modes. See the [test guide](docs/testing.md).
