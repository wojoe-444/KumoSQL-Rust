### New

- **Check contracts on your own rows.** `contracts-check` runs the check query of each contract on local files or a DuckDB database and says which hold, which are violated and which could not be checked. `mine-facts` reads one check query and prints the facts it states as a contract manifest.
- **Counterexamples as data.** `prove --counterexample` and `query-containment --counterexample` print the rows that show the difference.
- **Contracts for the MCP tools.** `mcp serve` and `mcp call` take `--contracts` and `--contracts-policy`, so `compare_queries` can rest a proof on a manifest.
- **Job histories in several files.** `--jobs` repeats for `lineage`, `impact`, `unused-columns`, `table-usage`, `workload`, `model-costs`, `measured-savings`, `repeated-work` and `advisor`. The last six also take `--from` and `--to`, and count a job that two files hold once.
- **Outside readers of metrics.** `metric-candidates` and `metrics consistency` take `--usage`, which adds the readers of a usage export to the reach of a metric.
- **`catalog check` compares a catalog with its sources.** `--malloy` finds references to measures that do not exist, and `--project` finds tables that the project neither builds nor declares.
- **`assets notebook` takes `--project` and `--dataset`** for table names that leave them out.

### Changed

- **Rust API.** The `jobs` fields of `Request::CompiledLineage`, `Request::ProjectLineage`, `ImpactView` and `UnusedColumnsArgs` are lists of paths, and those of the cost reports are a `JobHistory`. `catalog_check` takes the sources to compare with.
