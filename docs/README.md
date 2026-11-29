# KumoSQL-Rust documentation

[Plain-language guide](../docs_simple/README.md) · [CLI reference](../README.md#the-kumosql-command-line) · [Workspace architecture](../ARCHITECTURE.md)

[Getting started](getting-started.md) installs the Rust binary and walks through an offline proof, rewrite, local query, and project report.

| Guide | What you can do |
| --- | --- |
| [SQL proofs and rewrites](rewrite-rules.md) | Compare two queries, inspect the evidence, and apply checked cleanup rules |
| [GoogleSQL evaluation and types](gsql-eval.md) | Evaluate SQL on local files and find the parser and type-inference libraries |
| [Dataform repositories and lineage](pipeline-analysis.md) | Trace columns through projects and scheduled jobs, review impact, and check definitions |
| [Cost and change reports](cost-and-change-reports.md) | Compare snapshots and turn a report into a CI check |
| [Project refactoring](refactor.md) | Prove table equivalence, reduce a project, and review patches |
| [Running one query](query-runner.md) | Run a read-only query with BigQuery, local files, or DuckDB |
| [Data profiling and reconciliation](data-profiling.md) | Measure columns and keys, compare tables, and explain expected differences |
| [Local browser UI](ui.md) | Open a project, inspect results, and run a smoke test |
| [MCP server](mcp-server.md) | Give an agent bounded, read-only answers about a project and its data |
| [Workbooks, notebooks, and the asset index](asset-index.md) | Inspect BI assets, find cross-project references, and plan table renames |
| [Join ordering](joinorder.md) | Estimate join sizes and plan joins through the Rust library |
| [Testing and benchmarks](testing.md) | Run the Rust workspace checks and find the shared prover canary |

The [upstream reference](upstream/README.md) contains the imported Python KumoSQL guides, diagrams, and benchmark history.
