# KumoSQL-Rust

KumoSQL is a Rust library for analyzing GoogleSQL and Dataform projects. It can trace where a column comes from, assess what a change would affect, prove two queries equivalent, and verify SQL rewrites. It also provides a local SQL evaluator, profiling and reconciliation, and tools for inspecting Tableau workbooks and Jupyter notebooks.

[Embed KumoSQL in an application](docs/embedding-guide.md) · [Language server](docs/language-server.md) · [Arrow exchange](bindings/arrow/README.md)

## New in 0.4.4

- **Enterprise semantic repositories:** `kumosql.yaml` `semantic.*` and `semantic.logical_tables` wired end-to-end across CLI, `kumosql-api`, Python, and path-based MCP tools (`check_fd_contracts`, `check_stand_ins`, `semantic_coverage`, `cube_plan`); flat inheritance-driven `kumosql/output-spec/v1` with stacked/joined product planning and structural assertions; real-world `stand-in/v1` and `fd-contract/v1` upgrades with Dataform table-name resolution; Malloy `serve` temporal filters, `pick`, `?`, `join_many` symmetric aggregates, and timeframes; richer `kumosql/catalog/v1` with `kumosql catalog import` (OpenMetadata); and column-map `--schema` snapshot loading.
- **Architectural planning and test recommendations:** `kumosql plan-refactor` plans stand-in replacement, shared cubes, shared models, and dead-upstream sweeps as a proved `kumosql/plan/v1` dry run under a strict `--max-seconds` deadline; `kumosql suggest-tests` (and `plan-refactor --suggest-tests`) ranks read-only BigQuery checks and draft contracts by refactor unlock impact; `kumosql shared-core` finds models that repeat one core of joins and columns and the base they could share; `kumosql report-map` maps a SQL report onto your Malloy models, with a draft query and a comparison query ([guide](docs/report-map.md)).
- **Refactoring and prover upgrades:** refactors assume enabled, retained Dataform assertions pass (`--strict-admission` restores strict mode), migrate assertions cleanly across folds, analyze AST volatility, extract/subsume near-duplicate supersets, reuse equivalent non-inlinable CTEs and additive `COUNT`/`COUNTIF` rollups, bring `consolidate` to parity with `reduce`, and fix an out-of-bounds panic in `model_reuse::lineage_candidates`.
- **Large-project performance:** 3x–151x `--release` speedups on 500–600+ model Dataform projects across `reduce`, `plan-refactor`, `actions`, `overlap`, `rollups`, `untangle`, `shared-models`, `pipeline-graph`, `coverage`, and `transforms` via delta moves, bitset/inverted indexes, AST/profile caching, direct in-memory drift evaluation, and deterministic `std::thread::scope` parallelism with byte-identical output. See the [changelog](CHANGELOG.md#044-2026-12-21).

## New in 0.4.3

- **Semantic layer and Malloy:** new `kumosql check-malloy` command, inline `extend { ... }` and `timezone:` / alternation / regex expressions in `kumosql serve`, composite `concat(...)` primary keys, `export { ... }` and `malloy_ignore`, semantic catalog (`kumosql/catalog/v1`) and OpenMetadata export, typed `fd-contract` / `stand-in` contracts, and product-level `output-spec/v1` with `cube-plan --emit-sqlx`.
- **Offline MCP and CLI ergonomics:** expanded closed-world MCP tools with cursor pagination, `--compiled` across all project commands, `reduce` move axes/ranking, shared `WITH` folds, configurable `--max-sql-bytes`, rejection histograms, and streaming `warehouse-lineage` with compact/JSONL output.
- **Metrics and proofs:** ranked `metrics consistency` report with acknowledgements, CI gate and bounded `--max-proofs`, BI calculated fields, per-rule `rewrite` with `--schema`/`--facts`/`--contracts`, proof tiers and unlockers on `consolidate`/`shared-models`, wildcard expansion in `semantic-parity`/`simplify-fd`, and additional sound `query-containment` and `replay` checks.
- **SQL generation, DuckDB, SQLX, and Dataform:** 500k-char bound for generated read-only SQL in `fingerprint-sql`/`reconcile-sql`, tie-free calendar and sample checks, expanded DuckDB translations (`AT TIME ZONE`, array subscripts, `UNNEST`, interval arithmetic, `LEFT`), SQLX validation/formatting/fixing improvements, and Dataform `includes/` subfolder loading with expanded JS subset and pipeline diagnostics. See the [changelog](CHANGELOG.md#043-2026-12-20).

## New in 0.4.2

- [Metric consistency](docs/metric-consistency.md): a canonical definition for each output column, discovery of columns that are probably the same metric, and an explained diff between two definitions.
- 34 more library operations are CLI commands and Python functions, and `kumosql assertions` audits declared assertions and documented keys. A `kumosql.yaml` [config file](docs/config.md) lets commands run with no arguments, and `kumosql capabilities` lists them all.
- Verdicts carry typed unknown reasons, assumption categories with a configurable admission policy, read-only check SQL for data assumptions, and [replayable proof records](docs/proof-records.md).
- Project commands accept compiled Dataform output, a repository root or git revisions, and infer source schemas when none are declared.
- Four prover soundness fixes, and statements that read a view now check its body for nondeterminism. See the [changelog](CHANGELOG.md#042).

## New in 0.4.1

- [Cube planning](docs/cube-plan.md) proposes shared intermediate tables for aggregate outputs and proves each roll-up from them.
- `kumosql untangle` scores a pipeline's complexity, duplication, wrapper models and DAG tangle, with optional usage rollup from local exports.
- `kumosql semantic-parity` checks whether a legacy query can be rebuilt from a replacement table, view or star schema.
- Column-agreement facts, YAML contract manifests, and a new `kumosql-lineage` crate that interprets whole BigQuery scripts.
- `DISTINCT` over a declared key and statement proofs now check column types and collations. See the [changelog](CHANGELOG.md#041).

## New in 0.4.0

- [Warehouse column lineage](docs/warehouse-lineage.md) builds one table from BigQuery job history: a row per table, writer and column with the writer's job id and end time, the chain of intermediate tables, and a typed reason for every gap, plus a status for every referenced table. It runs locally on exports you supply.
- Job lineage traces every writer of a table, including `INSERT`, `MERGE`, `UPDATE` and `DELETE` scripts, and follows temporary and dropped intermediate tables back to the statements that built them.
- An [`INFORMATION_SCHEMA.COLUMNS` export](docs/pipeline-analysis.md#resolve-columns-against-a-warehouse-schema-snapshot) resolves columns, expands `SELECT *`, maps `INSERT` without a column list by position, and reports sources that no longer exist.

## New in 0.3.6

- `Query::fix` and `kumosql fix` apply [eight SQLFluff fixes](docs/sqlfluff-fixes.md) to GoogleSQL and Dataform SQLX. The result includes the edited SQL and the codes that changed it.
- Column lineage now traces [scalar SQL functions](docs/scalar-udfs.md) through their bodies. Pipeline and job analysis follow [stored procedures and temporary tables](docs/pipeline-analysis.md#scripts-and-stored-procedures) and resolve `EXECUTE IMMEDIATE` when script constants determine the SQL text.
- The evaluator returns a date range error for extreme `INT64` day and month offsets.

## New in 0.3.5

- `kumosql::Kumo` analyzes one SQL or SQLX string through a cached [`Query`](docs/query-api.md), keeps a Dataform project open across edits in a [project session](docs/project-session.md), and inspects editor buffers within byte budgets.
- [Feature profiles](docs/feature-profiles.md) build only the parser and formatter, the prover, or the Dataform and lineage modules.
- [Relational and business checks](docs/business-checks.md) generate zero-row SQL for join match counts, disjoint keys, overlapping periods and invoice reconciliation.
- `kumosql to-sqlx` proposes Dataform SQLX files from GoogleSQL scripts, workbooks and BigQuery job exports.
- Proofs that depend on generated keys, ambiguous SQLX bindings or possible FLOAT64 NaN values now return unknown or are refused at admission.

Upgrading from 0.3.2 with `default-features = false`? Add the features you use. See the [changelog](CHANGELOG.md#migrating-from-032).

Try the [offline Dataform walkthrough](docs/dataform-to-proof.md) to see how one assertion changes the decision to remove a join.

## Choose an interface

| Interface | Install | Use it for |
| --- | --- | --- |
| Rust library | `cargo add kumosql@=0.4.4` | Typed results, project state, custom admission policies and every module below |
| Command line | `cargo install kumosql-cli --version '=0.4.4' --locked` | Versioned JSON reports from a shell or CI job |
| Report API | `cargo add kumosql-api@=0.4.4` | The CLI's JSON reports as typed Rust values, without a process or argument parser. See [embedding reports](docs/embedding.md). |
| Inline protocol and bindings | `cargo add kumosql-protocol@=0.4.4` or [Python wheels](https://github.com/wojoe-444/KumoSQL-Rust/releases/tag/v0.4.4). Other bindings build from a checkout. | One JSON request per SQL string from Python, JavaScript (WebAssembly), C or another host. See [inline requests](docs/inline-protocol.md). |

All of them run offline on your machine. Only the library's optional `bigquery` feature contains an HTTPS client.

## Use in a Rust project

Add the library from crates.io with Rust 1.90 or newer.

```sh
cargo add kumosql@=0.4.4
```

```rust
use kumosql::prover::{prove_equivalent, ProveOptions};

fn main() {
    let proof = prove_equivalent("SELECT 1 + 2 AS n", "SELECT 3 AS n", &ProveOptions::default());
    println!("{:?}", proof.status);
    assert!(proof.proven());
}
```

By default, the prover compares column names and counts duplicate rows, but ignores row order. `Unknown` means the prover could not decide, not that the queries differ.

A proof holds for KumoSQL's model of GoogleSQL under the assumptions it lists, such as declared keys, non-null columns and contracts. It does not check that those assumptions hold in your data, and it is not a statement about BigQuery's execution. Lean models cover only the decision paths listed in the [proof inventory](experiments/proof-coverage/README.md), which also lists open assumptions. Before applying a change automatically, require the separate [admission decision](docs/equivalence-contract.md#admission-in-rust). See [what a verdict guarantees](docs/equivalence-contract.md).

See the [Rust guides](docs/README.md), [API reference](https://docs.rs/kumosql/0.4.4), [getting-started guide](docs/getting-started.md), and [workspace architecture](ARCHITECTURE.md). The [examples gallery](https://wojoe-444.github.io/KumoSQL-Rust/) shows ways to visualize KumoSQL's lineage, impact and table output for a real Dataform project.

| Task | Rust module |
| --- | --- |
| Parse, format, and check SQL | `sql`, `types` |
| Evaluate GoogleSQL on local data | `eval` |
| Prove equivalence and verify rewrites | `prover`, `rewrite` |
| Declare [facts](docs/facts.md) and select [contracts](docs/contracts.md) for proofs | `facts`, `contracts` |
| Generate [violation queries and Dataform assertions](docs/violation-sql.md), and [join match, disjoint key, period and invoice checks](docs/business-checks.md) (one request from the CLI or Python), without executing them | `checks` |
| Load Dataform projects and trace lineage and impact | `pipeline` |
| List Dataform actions, summarize how each table transforms its inputs, and read Malloy models and field paths | `pipeline` |
| Profile data, check keys, and reconcile tables | `analysis` |
| Check whether Malloy `run:` statements serve a table, and whether one column's values are contained in another's | `analysis` |
| Read local DuckDB databases through an installed DuckDB program | `duckdb` |
| Generate change reports and plan project refactors | `refactor` |
| Inspect workbooks, notebooks, and data-asset references | `assets` |
| Dry-run or submit bounded queries to your own BigQuery project | `bq`, with the optional `bigquery` feature for the built-in HTTPS transport |
| Embed the MCP protocol on streams you provide | `mcp`, with the optional `mcp` feature |
| Convert GoogleSQL scripts, workbooks and job exports to Dataform SQLX | `pipeline::to_sqlx::convert` |

Use `kumosql to-sqlx workbook.sql` or `kumosql.to_sqlx(sql="CREATE TABLE ds.t AS SELECT 1 AS id")` in Python. Both return proposed files and warnings without writing files. Review [conversion limits](docs/cli.md#kumosql-to-sqlx-sql-file) before deploying.

The default features include every module above except `mcp`. To build only what an application uses, turn them off and name a profile, for example `default-features = false, features = ["parser", "formatter"]`, `["proof"]` or `["dataform", "lineage"]`. See [feature profiles](docs/feature-profiles.md) for the modules each feature exposes, dependency counts and migration notes.

## Use from the command line

[Fix SQLFluff diagnostics in SQL and Dataform SQLX](docs/sqlfluff-fixes.md) with Rust `kumosql::fix_sql`, Python `kumosql.fix_sql`, or `kumosql fix`.

The published `kumosql` CLI prints one offline JSON report per command: Dataform actions and lineage, Malloy models, formatting, verified rewrites, proofs, contract and business checks, and SQLX conversion.

```sh
cargo install kumosql-cli --version '=0.4.4' --locked
kumosql actions my_dataform_project --pretty
```

Every document starts with a versioned `schema` key and has a JSON Schema (`kumosql schema actions`). Try the [offline examples](docs/testing-0.3.md). See the [CLI guide](docs/cli.md) for lineage, proof admission and contract checks.

## Use from Python

The `kumosql` Python package runs the same commands in-process and returns each document as a `dict`, identical to the command's JSON output. Wheels for Linux, macOS and Windows (CPython 3.9 and newer) are attached to each GitHub release.

```python
import kumosql

doc = kumosql.load_actions("my_dataform_project")
print(doc["schema"], len(doc["actions"]))
```

See the [Python guide](docs/python.md).

## Privacy and data handling

**KumoSQL has no telemetry and no central service.** The maintainers receive no usage events, crash reports, queries, credentials, or results from the library. Local analysis runs on your machine. Files that you explicitly save, along with local logs and caches produced by the operations you call, stay on your machine.

Applications can call the BigQuery APIs explicitly and supply their own Google Cloud credentials and project. In that case, requests go to Google Cloud and submitted queries run in that project. The built-in HTTPS transport requires the `bigquery` Cargo feature. The Git APIs can also fetch from a remote you choose. At runtime, enabling a feature alone starts no background service or network request. The `kumosql` command is built without the HTTPS transport and reads only the local paths you give it.

## Develop KumoSQL

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-features
```

The Python bindings in `bindings/python` are a separate Cargo workspace with their own checks. See [Develop](docs/python.md#develop) in the Python guide.

The optional BigQuery HTTPS transport uses the platform TLS stack. On Linux it can require OpenSSL development headers and `pkg-config`.

### Windows

The MSVC toolchain needs the Visual Studio Build Tools linker. The GNU toolchain also requires `dlltool.exe` on `PATH`. MSYS2's UCRT64 package `mingw-w64-ucrt-x86_64-binutils` provides it. See the [CI workflow](.github/workflows/ci.yml) for the Windows build setup.
