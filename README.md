# KumoSQL-Rust

A full Rust rebuild of [KumoSQL](https://github.com/wojoe-444/KumoSQL): deterministic, test-verified BigQuery SQL and Dataform analysis, column-level lineage, change impact, equivalence proving, pure-Rust GoogleSQL evaluation, verified SQL rewrites, table profiling, reconciliation, an agent-facing MCP server, and a local browser UI — compiled to a fast, self-contained Rust binary.

## Core Questions

1. **What depends on this query, table, or column?** Whole-pipeline Dataform/SQL loading, model & column lineage, lineage filters, and change-impact analysis.
2. **Where is the same work being done repeatedly?** Exact & near-duplicate SELECT clustering, expression/CASE-ladder search, overlap & rollup detection, and cost attribution.
3. **Can a proposed change be shown to preserve behavior?** Deterministic rewrite rules verified by algebraic/structural proof, constraint/SMT proving, pure-Rust GoogleSQL synthetic-data execution, and optional BigQuery dry runs. Unknown is always preferred to wrong.

## Workspace Architecture

See [ARCHITECTURE.md](ARCHITECTURE.md) for the crate dependency graph and feature map.

## Building & Testing

```sh
cargo test --workspace
cargo build --release
```
