# KumoSQL-Rust

KumoSQL is a Rust library for analyzing GoogleSQL and Dataform projects. It can trace where a column comes from, assess what a change would affect, prove two queries equivalent, and verify SQL rewrites. It also provides a local SQL evaluator, profiling and reconciliation, and tools for inspecting Tableau workbooks and Jupyter notebooks.

[Embed KumoSQL in an application](docs/embedding-guide.md) ? [Language server](docs/language-server.md) ? [Arrow exchange](bindings/arrow/README.md)

## Use in a Rust project

Add the library from crates.io with Rust 1.90 or newer.

```sh
cargo add kumosql@0.3.2
```

```rust
use kumosql::prover::{prove_equivalent, ProveOptions};

fn main() {
    let proof = prove_equivalent("SELECT 1 + 2 AS n", "SELECT 3 AS n", &ProveOptions::default());
    println!("{:?}", proof.status);
    assert!(proof.proven());
}
```

By default, the prover compares column names and counts duplicate rows, but ignores row order. Review the assumptions behind a proof before changing production SQL. `Unknown` means the prover could not decide, not that the queries differ.

See the [Rust guides](docs/README.md), [API reference](https://docs.rs/kumosql/0.3.2), [getting-started guide](docs/getting-started.md), and [workspace architecture](ARCHITECTURE.md). The [examples gallery](https://wojoe-444.github.io/KumoSQL-Rust/) shows ways to visualize KumoSQL's lineage, impact and table output for a real Dataform project.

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

In builds from this source, use `kumosql to-sqlx workbook.sql` or `kumosql.to_sqlx(sql="CREATE TABLE ds.t AS SELECT 1 AS id")` in Python. Both return proposed files and warnings without writing files. Review [conversion limits](docs/cli.md#kumosql-to-sqlx-sql-file) before deploying.

The default features include every module above except `mcp`. To build only what an application uses, turn them off and name a profile, for example `default-features = false, features = ["parser", "formatter"]`, `["proof"]` or `["dataform", "lineage"]`. See [feature profiles](docs/feature-profiles.md) for the modules each feature exposes, dependency counts and migration notes.

## Use from the command line

The published `kumosql` CLI prints offline JSON reports for Dataform actions, Malloy sources and field paths, table transforms, Malloy serving checks, and profile value containment.

```sh
cargo install kumosql-cli --version '=0.3.2' --locked
kumosql actions my_dataform_project --pretty
```

Every document starts with a versioned `schema` key and has a JSON Schema (`kumosql schema actions`). Try the [0.3.2 examples](docs/testing-0.3.md). See the [CLI guide](docs/cli.md) for lineage, proof admission and contract checks.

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
