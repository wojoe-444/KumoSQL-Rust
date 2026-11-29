# Join ordering and cardinality

The Rust join-order planner is a library in [`kumosql_analysis::joinorder`](../crates/kumosql-analysis/src/joinorder.rs). It estimates cardinalities and compares plans for supported inner and cross joins over plain tables.

1. Parse the SQL with `parse_join_query` to get relations, filters, equi-join edges, and residual predicates.
2. Gather offline table statistics with `collect_statistics_with` or read them with `Statistics::load`. The versioned gzip format is shared with Python. Rust can also load its earlier JSON format.
3. Estimate cardinalities with `FactorEstimator` and build a plan with `optimize`. Estimates use sampled rows, join-key frequency bins, and explicitly stored rows for frequent unique keys.
4. Apply a plan to the original query with `try_to_sql`, which reports when it cannot preserve semantics. The original projection, grouping, and ordering matter when evaluating a proposed reorder.

A plan ranks alternatives under a cost model and sampled statistics. See [the KumoSQL-Rust architecture](../ARCHITECTURE.md) for the crate boundary and the [original join-ordering guide](upstream/docs/joinorder.md) for the estimator's background.
