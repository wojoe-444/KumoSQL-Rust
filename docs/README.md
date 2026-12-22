# KumoSQL-Rust documentation

In brief: KumoSQL is a library for Rust programs. It helps you find where data comes from, see what might change if you edit a query, and check whether two versions agree. See also [privacy and data handling](../README.md#privacy-and-data-handling).

Start with the [application embedding guide](embedding-guide.md) for Rust, Python, JavaScript, C, editors and Arrow.

[Getting started](getting-started.md) walks through adding the crate, proving a SQL change, generating a key check, evaluating a query, and loading a local project. The [API reference](https://docs.rs/kumosql/0.4.4) describes the available Rust functions, types, and options.

| Guide | What you can do |
| --- | --- |
| [From Dataform to a safe rewrite](dataform-to-proof.md) | Run an offline example that turns an assertion into a key check and explains when a join can be removed |
| [Feature profiles](feature-profiles.md) | Build only the parser, formatter, proof, Dataform or rewrite modules an application uses |
| [SQL proofs and rewrites](rewrite-rules.md) | Compare two queries and apply checked cleanup rules |
| [Known differences](known-differences.md) | Record accepted differences between an old and a new model, so a comparison that differs only inside them reads `known_difference` instead of `broken`, and so reconciliation SQL checks their expected size |
| [BigQuery verdict contract](equivalence-contract.md) | Interpret proofs, counterexamples and limits on automatic substitution |
| [Local proof replay](proof-certificates.md) | Check a supported certificate against independently supplied queries and options |
| [Comparison guarantees](comparison-guarantees.md) | Check how coercions and NULLs affect join bounds and keys |
| [GoogleSQL evaluation and types](gsql-eval.md) | Parse SQL and evaluate queries on in-memory tables |
| [Facts and derivations](facts.md) | Declare scoped contracts with explicit SQL semantics and explain what follows from them |
| [Assertions as facts](assertion-facts.md) | Turn Dataform assertions into facts without strengthening what they check |
| [Violation SQL and Dataform assertions](violation-sql.md) | Turn a fact into a zero-row check, a standalone script or a Dataform assertion |
| [Relational checks](relational-checks.md) | Require each row to match a bounded number of rows in another table, or two tables to share no key |
| [Cube planning](cube-plan.md) | Plan shared intermediate cubes for aggregate outputs over fact and dimension tables, with cube-on-cube roll-up proofs and a cost comparison |
| [Metric consistency](metric-consistency.md) | Find output columns that compute the same metric differently and explain how they differ: a canonical definition of each column (aggregate, measure, condition, ratio, scale, row scope, time window, grain, fan-out risk, null handling), candidate discovery, a logic diff, a proof or counterexample, and a ranked report with acknowledgements and a CI gate. Includes a worked example |
| [CI gates with a stored baseline](baseline-gates.md) | Store a quality baseline (scores per axis and group, finding fingerprints) in a committed file, and gate `untangle` and `change-report` runs against it: `--fail-on-regression`, `--max-score-delta`, `--fail-on new-findings[:kind]`, `--fail-on behavior_change`. Exit status 3 marks a gate failure, 2 an input error |
| [Typed business checks](business-checks.md) | Generate zero-row checks for non-overlapping effective periods and invoice-to-line reconciliation, and run all four business checks from the CLI or Python in one request |
| [Functional dependencies](functional-dependencies.md) | Declare `a -> b`, with scope and `NULL` semantics, and let the prover simplify `GROUP BY`/`DISTINCT`, prove grouping rewrites and judge tie determinism, with the exact premises listed |
| [Standalone contracts and the prover](contracts.md) | Load a manifest of contracts, admit them under a policy and hand the prover only what is admitted |
| [Row conditions in proofs](row-conditions.md) | Ranges, enums, cross-column inequalities and guarded nullability in predicate and expression proofs, with exact premises |
| [Analyzing one query](query-api.md) | Get tables, columns, lineage, checks, types, formatting and verified rewrites for one SQL or SQLX string |
| [Dataform projects and lineage](pipeline-analysis.md) | Trace columns through projects and scheduled jobs, and assess changes |
| [Warehouse column lineage from job history](warehouse-lineage.md) | Turn a job-history export, a schema snapshot and a list of roots into one lineage table per writer and column, with table statuses and typed gaps, as JSON, JSON lines or CSV |
| [Job-lineage table against the repository](job-lineage-compare.md) | Compare a staged table of what jobs read (job, table, column, user, time) with the project's lineage: reads it does not explain, and edges no job exercised in a window |
| [Scalar SQL functions in lineage](scalar-udfs.md) | Trace calls of BigQuery SQL UDFs through their bodies, supply external definitions, and review calls left as written |
| [The analysis cache](analysis-cache.md) | Re-analyse only the files a change affects: an opt-in on-disk cache of script readings and column traces, with hit and miss counts and `kumosql cache clear` |
| [Project sessions](project-session.md) | Keep a Dataform project open in memory across edits, with incremental analysis |
| [Cost and change reports](cost-and-change-reports.md) | Compare snapshots and turn a report into a CI check |
| [Markdown and SARIF for pull requests](ci-output.md) | Print `change-report`, `untangle` and `project-checks` as a size-capped pull request comment or as SARIF 2.1.0 with findings at the `.sqlx` line |
| [Proof records, replay, work budgets and the proof cache](proof-records.md) | Audit a proof, check it again offline, stop a reduction at a deterministic point and reuse proofs across runs |
| [Project refactoring](refactor.md) | Prove table equivalence, reduce a project, and review patches |
| [Finding shared cores](shared-core.md) | Find models that repeat the same joins and derived columns, and the one base they could read instead |
| [Mapping a SQL report onto a Malloy model](report-map.md) | Which fields of the model mean the same as a report's columns, with a draft `.malloy` file and a comparison query |
| [Suggesting checks to unlock refactors](suggest-tests.md) | Rank read-only BigQuery checks and stand-in hypotheses by how many conditional refactors they would unlock |
| [Stacking transformations and re-verifying](stacked-transformations.md) | Exclude or pin moves of a reduction, re-prove an edited project or git revision against its base, and prove a plan of several steps against the original in one step |
| [Running one query](query-runner.md) | Use the local evaluator, DuckDB, or a BigQuery project |
| [Data profiling and reconciliation](data-profiling.md) | Measure columns and keys, and compare tables |
| [MCP server](mcp-server.md) | Run `kumosql mcp serve` for an agent, or expose the same bounded tools over your own streams |
| [The `kumosql` command](cli.md) | Print JSON reports on actions, Malloy models, transforms, serving and containment |
| [Python bindings](python.md) | Get the same reports as Python dicts from the `kumosql` package |
| [Workbooks, notebooks, and the asset index](asset-index.md) | Inspect BI assets, find references, and plan renames |
| [Targeted lineage and column impact](targeted-lineage.md) | Ask where one column comes from and what is built on it, count edges, and stream one record per edge |
| [Readers outside the project](external-consumers.md) | Read BI workbook, scheduled job and warehouse reader exports in one format, and list the consumers a change reaches |
| [Importing report dependencies](report-dependencies.md) | Assess report impact from local declarations and OpenMetadata records |
| [Semantic catalog and OpenMetadata export](semantic-catalog.md) | Load and validate reference-only `kumosql/catalog/v1` governance catalogs, export deterministic OpenMetadata JSON, and import local OpenMetadata entity files |
| [Semantic layer repository layout](semantic-e2e.md) | Configure a Dataform + Malloy semantic repository with `kumosql.yaml` (including `semantic.logical_tables`) and run the end-to-end semantic workflow |
| [Walkthrough: removing an unused join](join-removal-walkthrough.md) | Follow one join removal from proofs and contracts to dashboard fields, with the evidence still missing |
| [Join ordering](joinorder.md) | Estimate join sizes and plan joins |
| [Testing KumoSQL 0.3](testing-0.3.md) | Review release-specific checks |
| [GoogleSQL evaluator conformance](googlesql-conformance.md) | Replay typed results and inspect the native evaluator baseline |
| [GoogleSQL output types](googlesql-types-benchmark.md) | Compare Rust and SQLGlot against typed fixtures |
| [DuckDB translation](googlesql-duckdb-translation.md) | Check translated queries against GoogleSQL results |
| [GoogleSQL analyzer](../experiments/googlesql-analyzer/README.md) | Compare name resolution, types and query acceptance |
| [GoogleSQL signatures](../experiments/googlesql-signatures/README.md) | Regenerate sample type rules and inspect differences between upstream versions |
| [Ternary logic partitioning](ternary-partition-testing.md) | Generate, shrink and replay seeded evaluator and rewrite tests |
| [Testing and benchmarks](testing.md) | Run the Rust workspace checks and prover canary |
| [Maintenance cost audit](maintenance-cost-audit.md) | Review dependency costs, build and test times, churn and evaluator disagreements |
| [Challenging successful proofs](proof-challenge.md) | Try to falsify proofs offline with an independent evaluator and checked premises |
| [Upstream regression intake](upstream-regression-intake.md) | Review another engine's fixes over a pinned range and replay accepted regressions offline |

The [Python reference archive](upstream/README.md) preserves historical guides and benchmarks for the separate Python implementation.
