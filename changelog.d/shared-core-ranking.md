### Fixed

- **`shared-core` clusters and ranking.** Models that repeat a core of two or more joins now land in one cluster even when some add lookup joins or define a column their own way, and one common join no longer chains different cores together. A base is never built on a set operation or other non-table (no more `(a set operation)_core`); such a cluster is counted in `skipped`. Clusters you can act on rank ahead of a new base with neither SQL nor a rewrite.
