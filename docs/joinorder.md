# Join ordering and cardinality

The join-order planner is available as [`kumosql::analysis::joinorder`](../crates/kumosql-analysis/src/joinorder.rs). It estimates cardinalities and compares plans for supported inner and cross joins over plain tables.

1. Parse the SQL with `parse_join_query` to get relations, filters, equi-join edges, and residual predicates.
2. Gather offline table statistics with `collect_statistics_with` or read them with `Statistics::load`. The versioned gzip format is shared with Python. Rust can also load its earlier JSON format.
3. Estimate cardinalities with `FactorEstimator` and build a plan with `optimize`. Estimates use sampled rows, join-key frequency bins, and explicitly stored rows for frequent unique keys.
4. Apply a plan to the original query with `try_to_sql`, which reports when it cannot preserve semantics. The original projection, grouping, and ordering matter when evaluating a proposed reorder.

## From the command line

`kumosql join-order` plans a query from the data of its tables. Give one `.csv`, `.tsv`, `.json` or `.jsonl` file for each table:

```sh
kumosql join-order "$(cat query.sql)" --table orders=orders.csv --table customers=customers.csv --save-stats stats.gz
kumosql join-order "$(cat query.sql)" --stats stats.gz
```

NAME is the table as the query writes it. The last part of the name is enough. `--sample-rows` sets how many rows of each table to keep (100000 by default), and `--seed` picks the sample. `collected` in the output lists the rows read and kept.

`--save-stats` writes the statistics for later runs. They fit queries that join the same columns. The file holds rows of your tables, so keep it as private as the data. Nothing else is written, and no warehouse is read.

A plan ranks alternatives under a cost model and sampled statistics. See [the KumoSQL-Rust architecture](../ARCHITECTURE.md) for the crate boundary and the [original join-ordering guide](upstream/docs/joinorder.md) for the estimator's background.
