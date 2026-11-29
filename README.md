# KumoSQL-Rust

A Rust port of [KumoSQL](https://github.com/wojoe-444/KumoSQL) for deterministic BigQuery SQL and Dataform analysis. It includes column-level lineage into scheduled jobs, change impact, equivalence proving, GoogleSQL evaluation, verified SQL rewrites, table profiling, reconciliation and key checks, one-query runs, Tableau workbooks and Jupyter notebooks as text, a local data-asset index with table renames, SQLX config edits, Malloy and definition checks, an MCP server, and a local browser UI.

Start with the [KumoSQL-Rust documentation](docs/README.md) or the [plain-language guide](docs_simple/README.md).

## Core Questions

1. **What depends on this query, table, or column?** Whole-pipeline Dataform/SQL loading, model & column lineage, lineage filters, and change-impact analysis.
2. **Where is the same work being done repeatedly?** Exact & near-duplicate SELECT clustering, expression/CASE-ladder search, overlap & rollup detection, and cost attribution.
3. **Can a proposed change be shown to preserve behavior?** Deterministic rewrite rules verified by algebraic/structural proof, constraint/SMT proving, pure-Rust GoogleSQL synthetic-data execution, and optional BigQuery dry runs. Unknown is always preferred to wrong.

## Workspace Architecture

See [ARCHITECTURE.md](ARCHITECTURE.md) for the crate dependency graph and feature map.

The `kumosql_analysis::joinorder` library reads Python's versioned gzip statistics and earlier Rust JSON statistics. `collect_statistics_with` supports Python-style sampling and exact rows for frequent unique keys. `try_to_sql` applies a join plan to the original query and reports when a rewrite could change its meaning.

## Installing

Install the CLI from crates.io with `cargo install kumosql` and run `kumosql --help`. The published release is 0.1.0; build from this repository for changes made since then.
To reproduce the release's dependency versions, use `cargo install kumosql --locked`.

## Building & Testing

```sh
cargo test --workspace
cargo build --release          # the binary is target/release/kumosql
cargo install --path crates/kumosql-cli --locked
```

The workspace requires Rust 1.90 or newer. Cryptography (the RS256
service-account signer), the IANA time-zone database and BIGNUMERIC arithmetic are pure-Rust crates (`rsa`,
`chrono-tz`, `num-bigint`). The opt-in HTTPS transport uses the platform TLS stack: SChannel on Windows,
Security Framework on macOS, and OpenSSL on Linux. On Linux, building the CLI can require the OpenSSL development
package and `pkg-config` (for example, `libssl-dev` and `pkg-config` on Debian/Ubuntu).

CI (`.github/workflows/ci.yml`) runs `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D
warnings` and `cargo test --workspace` on Ubuntu and Windows (MSVC, and GNU as an informational job). Every test runs
offline: BigQuery, Dataform and GitHub are only ever reached through mocks.

### Windows

Both Windows toolchains work:

* **`x86_64-pc-windows-msvc`** (rustup's default on Windows) needs the Visual Studio Build Tools' linker, nothing
  else.
* **`x86_64-pc-windows-gnu`** links with the MinGW linker rustup bundles, but recent toolchains also call
  **`dlltool.exe`** to make import libraries, and rustup does not ship it. Without it a build stops with
  `error: error calling dlltool 'dlltool.exe': program not found`. Either of these provides it:

  1. **MSYS2 binutils.** Install [MSYS2](https://www.msys2.org/), then in its UCRT64 shell
     `pacman -S mingw-w64-ucrt-x86_64-binutils` (or `mingw-w64-x86_64-binutils` for the MINGW64 environment), and put
     `C:\msys64\ucrt64\bin` on `PATH`. Only binutils is needed: leave MSYS2's `gcc` off `PATH` so rustup's bundled
     linker is the one used.
  2. **An LLVM shim.** LLVM's `llvm-ar.exe` is a multi-call binary that behaves as `dlltool` when it is named
     `dlltool.exe`. Install LLVM (`winget install LLVM.LLVM`), copy `C:\Program Files\LLVM\bin\llvm-ar.exe` (or
     `llvm-dlltool.exe`) to a folder of its own as `dlltool.exe`, for example `%USERPROFILE%\.cargo\dlltool-shim`,
     and put that folder first on `PATH`. `dlltool --version` then prints `llvm-dlltool`.

  ```powershell
  # PowerShell, once per shell (or add both folders to the user PATH)
  $env:PATH = "$env:USERPROFILE\.cargo\dlltool-shim;$env:USERPROFILE\.cargo\bin;$env:PATH"
  $env:CARGO_BUILD_JOBS = "4"   # optional: keeps peak memory of the full workspace build down
  rustup default stable-x86_64-pc-windows-gnu
  cargo test --workspace
  ```

  ```sh
  # Git Bash / MSYS2
  export PATH="/c/Users/$USERNAME/.cargo/dlltool-shim:/c/Users/$USERNAME/.cargo/bin:$PATH"
  CARGO_BUILD_JOBS=4 cargo test --workspace
  ```

* **Tokio features.** The workspace enables an explicit, minimal tokio feature list (`rt-multi-thread`, `macros`,
  `net`, `sync`, `time`, `io-util`, `signal`) and never `full`: `full` turns on `parking_lot`, which together with
  tokio's Windows I/O features links test binaries that crash at load with `STATUS_ACCESS_VIOLATION` on
  `x86_64-pc-windows-gnu`. Crates take tokio through `tokio.workspace = true`; do not add `full` back.

## Quickstart

```sh
# Is the rewrite safe? 0 = proven, 2 = not proven, 3 = proven under conditions
kumosql prove-sql-equivalent before.sql after.sql

# Apply verified cleanup rules (the output is printed only when every rule succeeded)
kumosql rewrite-sql model.sql -r canonical -o model.clean.sql --check-idempotence

# Everything about a Dataform project: order, lineage, dead columns, coverage
kumosql pipeline-report path/to/dataform-project -o report.json

# What breaks if I drop this column?
kumosql pipeline-report path/to/project --assess drop_column --target proj.dataset.table.column

# A change report between two checkouts, rendered as a CI check and a PR comment
kumosql change-report base/ head/ -o change.json
kumosql ci-check change.json --comment-out comment.md --fail-on-unproven --exit-code

# Profile and reconcile local files offline with the pure-Rust evaluator
kumosql profile-table --file orders.csv
kumosql reconcile --file l=old.csv --file r=new.csv --left l --right r --key id

# The same on a local DuckDB database file (offline, read-only; needs the duckdb command-line program)
kumosql profile-table orders --duckdb shop.duckdb
kumosql reconcile --duckdb shop.duckdb --left orders --right orders_v2 --key id

# Run a query on local data
kumosql eval "SELECT status, COUNT(*) AS n FROM shop.orders GROUP BY status" --table shop.orders=orders.csv

# One read-only query, the same in PowerShell, cmd and bash: one ASCII JSON line, the rows in a file
kumosql q run query.sql -o result.json --project my-billing-project
kumosql q run - --dry-run --project my-billing-project < query.sql
kumosql q run query.sql --summarize --file orders=orders.csv      # offline, on local tables
kumosql q run query.sql --summarize --duckdb shop.duckdb          # offline, on a DuckDB file (needs the duckdb CLI)

# Is this a key? Does this join fan out?
kumosql key-check orders --key id --join customers --file orders=orders.csv --file customers=customers.csv
kumosql key-check orders --key customer_id --join customers --on customer_id=id --duckdb shop.duckdb

# Workbooks, notebooks, the asset index and renames
kumosql workbook find sales.twb "Profit Ratio"
kumosql notebook timeline analysis.ipynb --errors-only
kumosql assets ingest dataform path/to/project && kumosql assets readers sales.orders --since 90d
kumosql rename-asset sales.orders orders_v2 --plan -o rename.json && kumosql rename-asset --apply rename.json

# Edit SQLX config blocks (a preview unless --apply), check Malloy and definitions
kumosql sqlx-config edit path/to/project 'tags += "finance" where type in (table, view)'
kumosql check-malloy semantic/ --project path/to/project
kumosql definition-conflicts --project path/to/project

# The agent-facing MCP server and the local browser UI
kumosql mcp path/to/project --job-sql path/to/jobs --asset-index assets.json
kumosql ui --project path/to/project
```

## The `kumosql` command line

Every tool lives behind one binary, `kumosql <COMMAND>`. `kumosql --help`
lists them and `kumosql <COMMAND> --help` a command's options; `--help` only prints text, never does
any work, and is plain ASCII, so it prints on a cp1252 console.

### Inputs

* **SQL arguments** (`lift-subqueries`, `prove-*`, `rewrite-sql`, `dry-run`, `eval`) take a `.sql`
  or `.sqlx` file, `-` for standard input, or the SQL text itself
  (`kumosql prove-sql-smt "SELECT 1" "SELECT 1"`). `q run` takes only a file or `-`: SQL in an
  argument is cut at its first line by some shells, so it is never read from one.
* **Projects** are a Dataform project folder, a folder of `.sql` files, or the JSON of
  `dataform compile --json`. Source columns can be declared with `--source-schema FILE`
  (`{"p.d.t": {"id": "INT64"}}`, JSON or YAML). `--job-sql PATH` (`pipeline-report`, `mcp`, `ui`)
  loads a folder of scheduled-job SQL (scripts plus a `jobs.yaml` manifest) or a BigQuery
  job-history export beside the project, so lineage continues from a declaration into the job
  step that writes its table.
* **JSON output**: commands that report structured results print JSON (pretty-printed, keys in a
  stable order); the text-first commands take `--json` (`lift-subqueries`, `prove-sql-equivalent`,
  `rewrite-sql`, `dry-run`, `eval`, `incremental-report`, `scopes fields`, `workbook`, `notebook`,
  `rename-asset`, `sqlx-config`, `check-malloy`, `definition-conflicts`). Progress and diagnostics
  go to standard error, so standard output is always one document.

### Exit codes

| Code | Meaning |
| --- | --- |
| `0` | Success: proven, verified, unchanged, every row matched or explained, the gate passed. |
| `1` | Nothing matches (`workbook find`, an `assets` question about an unknown name), old names are left (`rename-asset --apply` / `--check`), or `prove-sql-sqlsolver` found no proof or optional runtime. |
| `2` | An error (invalid arguments, unreadable input, a parse error), or a proof that was not found: disproven, a counterexample, or unknown. |
| `3` | A check the command ran did not pass: a release gate failed, a rewrite or refactor is unproven, a proof holds only under conditions, rows are unexplained, rules are stale, a key is not a key, a Malloy key or column is contradicted, a patch, edit or rename was refused, a byte cap was exceeded, outputs differ. |
| `4` | Idempotence failed: running the rewrite rules on their own output changed it again. |

`q run` has its own codes, so a script can tell what to do next from the code alone:

| Code | `q run` |
| --- | --- |
| `0` | Success (a `--dry-run` that planned is a success too). |
| `1` | Other: the results file could not be written, or an unexpected error. |
| `2` | SQL error: it does not parse, is not one read-only `SELECT`, a pre-flight check found an error, it uses something `--duckdb` cannot translate, or BigQuery (or the local evaluator or DuckDB) rejected it. |
| `3` | Auth: no credentials, credentials refused, or access denied. |
| `4` | Network: BigQuery could not be reached, timed out, or is busy (HTTP 5xx, rate or quota limits); the same query may work later. |
| `5` | Byte cap: the dry-run estimate is over `--max-bytes`, or BigQuery refused the run under `maximumBytesBilled`. |
| `64` | Usage: a bad option, a missing or unreadable SQL file, or no billing project (with `--duckdb`: no DuckDB command-line program, or a database file it cannot open). |

### Safety defaults

* **Nothing reaches the network unless a flag asks for it.** BigQuery is contacted only with an
  explicit `--project` (`dry-run`, `profile-table`, `reconcile`, `rules check`, `key-check`),
  `--planner-project` (`rewrite-sql`) or `--fetch-schema` (`pipeline-report`, view definitions
  through the free `tables.get`; `--fetch-views-billed` adds the billed `INFORMATION_SCHEMA.VIEWS`
  lookup), and by `q run`, whose whole job is one query (in `--project`, else the billing project
  chosen in Settings; `--file` runs it offline, and `--duckdb` offline through the DuckDB program, which is never given network access or write access). The Dataform API only with
  `workflow-configs --project`; git remotes only with `--git` / `--repo`. Every BigQuery query is
  one read-only `SELECT`, dry-run first and refused over the byte cap (`--max-bytes`, else
  Settings). `mcp --offline` and `ui --offline` turn the opt-in calls off entirely.
* **Nothing edits a project folder** except `reduce-project --write` (only when the reduction
  verified), `sqlx-config edit --apply` (each file checked against its planned sha256 and read back),
  `rename-asset --apply` (all or nothing on each file's sha256, then a check) and
  `workbook patch --apply` (a patch verified by parsing the result again). `-o/--output`, `--patch`,
  `--plan`, `--csv`, `--comment-out` and friends write only the file you name.
* **Saved state lives in KumoSQL's data folder** (`KUMOSQL_HOME`, else the platform data
  directory): scopes, refactor choices, equivalences and the crosswalk, data profiles, the asset
  index (`asset-index/assets.json`) and the MCP server's analysed-index cache. Point `KUMOSQL_HOME`
  at a scratch folder to keep a run isolated.

### Commands

#### SQL and proofs

| Command | What it does | Exit codes |
| --- | --- | --- |
| `lift-subqueries SQL [-o FILE] [--report] [--json]` | Lift `FROM`/`JOIN` subqueries into CTEs (scripts and SQLX included). The output is withheld when a statement cannot be lifted. | 0 lifted, 2 failed |
| `prove-sql-equivalent LEFT RIGHT` | Conservatively prove two queries, scripts or SQLX files equivalent. `--respect-row-order`, `--schema FILE`, `--verifier-sql FILE` (bag-comparison SQL), `--conditional` (NOT NULL / unique / foreign-key conditions with check queries), `--explain-difference` (a verified "equivalent except when P"), `--emit-rule [--rule-name N] [--rule-output FILE]` (P as a known-difference rule for `reconcile`), `--extended-syntax`, `--json`. | 0 proven, 2 not proven, 3 conditional |
| `prove-sql-smt LEFT RIGHT` | The constraint-based prover, printing JSON (status, reason, assumptions, conditions, a checked counterexample). `--schema`, `--conditional`, `--explain-difference`, `--respect-row-order`, `--extended-syntax`, `--exact-arithmetic` (normalize sums and products under stated assumptions), `--timeout-ms` (default 5000, reports `timed_out` when the deadline leaves the result unknown). | 0 proven, 2 not proven, 3 conditional |
| `prove-sql-sqlsolver LEFT RIGHT` | The Rust constraint prover can fall back to a locally installed SQLSolver JAR. `--backend sqlsolver` selects the JAR directly and needs `--schema FILE`. `--check` checks for Java, `sqlsolver.jar` and the native libraries under `KUMOSQL_SQLSOLVER_HOME`. `--backend z3` runs an installed `z3` executable (`KUMOSQL_Z3`, else `PATH`; `--check --backend z3` looks for it) on an SMT-LIB encoding of single-`SELECT` queries over base tables (NULL-aware `INT64`/`BOOL`/`STRING` expressions, overflow-checked `+ - *`, inner joins) and never falls back to another prover: with no Z3 it says `Z3 unavailable`, and anything it does not encode is `not_proven`. `--timeout-s` bounds Java and Z3 execution. | 0 proven or runtime found, 1 unproven or unavailable, 2 invalid input |
| `rewrite-sql SQL -r RULE [-r RULE ...]` | Apply rewrite rules and verify every step. `--list-rules`; `-r canonical` runs every rule that can run together in a fixed-point order. `-o FILE`, `--check-idempotence`, `--allow-unproven`, `--synthetic-check --synthetic-schema FILE [--synthetic-seeds N]` (local evidence from the pure-Rust evaluator), `--planner-project P [--planner-location L] [--planner-compiled-original F --planner-compiled-rewritten F]` (opt-in BigQuery planning check), `--json`. | 0 proven or unchanged, 2 a rule failed, 3 unproven, 4 not idempotent |
| `evidence-summary PATH... -r RULE` | The anonymized share of changed outputs with useful evidence over files or folders (no file names or SQL are printed). `--min-changed N` withholds small percentages. | 0, 2 no files |
| `dry-run SQL --project P [--rewritten SQL] [--location L] [--json]` | A free BigQuery dry run: planning, bytes estimate and output schema; with `--rewritten`, whether both plan with the same schema. Rows are never compared; SQLX is refused before anything is sent. | 0 planned (same schema), 2 not |
| `eval SQL [--table NAME=FILE]... [--tables FILE] [--time-zone TZ] [--json]` | Run a GoogleSQL query with the pure-Rust evaluator over local `.csv`/`.tsv`/`.json`/`.jsonl` tables (types inferred). | 0, 2 analysis or runtime error, 3 unsupported (the evaluator declines rather than guess) |

#### Pipelines and change reports

| Command | What it does | Exit codes |
| --- | --- | --- |
| `pipeline-report ROOT` (or `--git URL [--branch B] [--refresh]`) | The whole-pipeline report: models, sources, order, cycles, reads and writes, dead columns, column lineage, diagnostics, graph, completeness and coverage. `--min-nodes N` and `--similarity RATIO` control the exact and near-duplicate SELECT sections. `--source-schema`, `--observed-reads FILE`, `--scope NAME`, `-o FILE`. `--job-sql PATH` (repeatable) adds scheduled-job steps as models; views the saved BigQuery catalog knows stop a trace as `opaque_view`, and `--fetch-schema [--fetch-views-billed]` reads their definitions instead. `--boundary FILE` adds the producers and consumers outside the repository (a `boundary` section, also in `--assess`). `--assess drop_column\|rename_column\|change_expression\|drop_table --target T` lists what a change affects (`safe_to_delete` is never claimed). `--sample-impact N [--seed S]` writes a review sheet; `--verdicts FILE` scores it. Release gates: `--min-coverage`, `--min-columns-traced`, `--min-accuracy`, `--min-precision`, `--min-recall`, `--min-sample-size`, `--require-complete`, `--thresholds FILE`. | 0, 2, 3 gate failed |
| `compare-outputs compare\|fingerprint\|drilldown ROOT` | BigQuery SQL comparing every model's output before and after a refactor (`--after-root`, `--before-/--after-project`, `-dataset`, `-dataset-suffix`, `-table-prefix`, `-table-suffix`, `--models`, `--ignore-column`, `--normalize COL=TEMPLATE`, `--where MODEL=PREDICATE`; `fingerprint --side`, `drilldown --model M --keys K --columns C --limit N`). | 0, 2 |
| `compare-outputs summarize RESULTS [AFTER] [--previous FILE]` | Summarise the exported results (or two saved fingerprint snapshots) per model, then suggest audit columns (load timestamps whose checksum alone changed) to skip with `--ignore-column`; `--previous` (an earlier run) confirms a suggestion (low to high confidence). Suggestions are never applied. | 0 all match, 2 no rows, 3 a model differs |
| `incremental-report ROOT [--seeds N] [--limit N] [--source-schema FILE] [--json]` | Check each incremental model against its full refresh under the append-only, late-and-duplicate and mutable contracts (evaluator-backed counterexample search). `--advise` instead says, for each full-refresh table, which incremental pattern it could use and what blocks it, with a Dataform sketch and per-run cost figures (`--table-bytes FILE`, `--changed-fraction F`). | 0, 2 |
| `change-report BASE HEAD` | Behavior, cost and consumer changes between two snapshots, with each model's evidence label. `--cost FILE`, `--base-source-schema`, `--head-source-schema`, `--scope`, `--no-overlaps`, `--explain-differences`, `--title`, `-o`. | 0, 2 |
| `ci-check REPORT` | Render a change report (`-` for stdin) as a check JSON (`--check-out FILE`) and a Markdown comment (`--comment-out FILE`). `--fail-on-unproven`. | 0, 3 failure with `--exit-code` |
| `scopes list\|add\|remove\|fields` | Saved scopes: `add NAME --field FIELD=V1,V2` or `--rule JSON` / `--rule-file FILE` (nested `all`/`any`/`not`), `--applies-to`; `fields [--root ROOT] [--observed-reads FILE]` lists the fields a rule can use. | 0, 2 |
| `workflow-configs GIT_URL` | Dataform workflow configurations (production schedules) of the repository linked to a git remote: offline from a saved listing (`--from-json FILE [--repo NAME]`), or from the Dataform API with `--project P [--location L]`. `--csv FILE`, `--production-release`. | 0, 2 |

#### Verified refactors

Every move is kept only when each observable output is proved equal; results are previews and patches.

| Command | What it does | Exit codes |
| --- | --- | --- |
| `prove-tables LEFT RIGHT --project DIR [--no-conditional] [--timeout-ms MS]` | Prove two models of a project return the same rows (layer by layer, then inlined). `--timeout-ms` (default 5000) limits each proof attempt; the result reports `timed_out` when an attempt ran out and the verdict is not equivalent. | 0 equivalent, 2 not proven, 3 conditional |
| `consolidate-tables DIR TARGET TABLE... [--stable-selection] [--timeout-ms MS]` | Fold intermediate tables into a target and prove the target unchanged (`--timeout-ms`, default 5000, limits each proof attempt; an attempt that runs out is not a proof and the result reports `timed_out`); refused (with the outside readers) when another model still reads a folded table. | 0 proven, 2 refused or error, 3 unproven |
| `equivalence list\|add\|remove\|suggest` | Saved column equivalences (`equal`, the only status a proof may assume) and crosswalk records (`differs`, `missing`): `add LEFT RIGHT [L=R ...] [--whole] [--status S] [--explanation RULE] [--evidence TEXT] [--verified-at YYYY-MM-DD]` (`-` for a table with no counterpart), `list [--status] [--table] [--column]`, `remove RIGHT [--left] [--status]` (default: every status). `suggest --project DIR --left SPEC --right SPEC [--source-schema] [--top N] [--min-score X]` ranks candidate pairs from what each column means (names, datasets, folders, prefixes or globs as specs) and saves nothing. | 0, 2 |
| `refactor DIR [--protect M] [--editable M] [--protect-scope S] [--editable-scope S] [--save]` | Search proved-safe moves (drop, merge, inline, rewrite) and print the Pareto front over complexity and model count. `--save` keeps the choices in the data folder. `--max-states`, `--max-seconds`. | 0, 2 |
| `minimize-tables CASE.json` | The lowest-complexity table set keeping every protected table (`{"tables", "protected", "sources", "dialect", "incremental"}`; `-` for stdin). `--max-seconds`. | 0, 2 |
| `reduce-project DIR --keep NAME...` | The smallest project that still produces the kept outputs, as a proved patch: `--patch FILE` (`-` for stdout), `--keep-assertions`, `--strict`, `--drop-only`, `--no-factor`, `--table-type view\|table`, `--max-seconds`, `--timeout-ms` (default 5000, limits each proof attempt, not the search; an attempt that runs out counts as not proved, the result reports `timed_out`, and `--write` writes nothing unless every kept output re-proved). **`--write` is the only option that edits a project folder**, and only when the reduction verified. | 0 verified, 2, 3 not verified |
| `shared-model DIR [GROUP] [--name N] [--kind view\|table] [--patch FILE] [--min-nodes N]` | List CTEs repeated across models, or the checked patch that moves one into a shared model (apply it with `git apply`). | 0 proven, 2, 3 not proven |

#### Data, profiles and reconciliation

| Command | What it does | Exit codes |
| --- | --- | --- |
| `profile-table [TABLE] --file FILE`, `--duckdb PATH` or `--project P` | Row count and per-column nulls, distinct values, min/max/mean, quartiles, string lengths and top values; saved under `data-profiles` for agents (`--name`, `--no-save`, `--profiles DIR`). `--format summary\|json`, `-o`, `--columns`, `--exclude`, `--sample-percent`, `--row-filter`, `--top-values`, `--no-values`, `--approximate`, `--dry-run`, `--max-bytes`. With `--duckdb PATH`, TABLE is a table of that DuckDB database (see below). | 0, 2, 3 over the byte cap |
| `reconcile --left L --right R --key K` | Compare two tables (names, `.sql` files or `SELECT` queries) joined on a key in one read-only query: keys only on each side, NULL-safe value mismatches with float tolerances (`--float-tolerance`, `--float-relative`, `--tolerance COL=ABS[:REL]\|COL=exact`), crosswalks (`--map FILE`, or `--map saved` for the saved `equal`, `differs` and `missing` entries linking the two tables), known-difference rules (`--rules FILE`), `--ignore`, `--include-samples`. The result proposes audit columns (load timestamps) to `--ignore`, never applied. Run offline with `--file NAME=FILE` or on a DuckDB database with `--duckdb PATH`, or on BigQuery with `--project`. `--sql-only`, `--dry-run`, `-o`. | 0 all matched or explained, 2, 3 unexplained rows or over the byte cap |
| `rules list --rules FILE` / `rules check --rules FILE ...` | Print known-difference rules, or re-run them on current data and flag rules that no longer explain any row or grew beyond `--growth-factor` / `--min-growth`. `rules check` takes the same `--file`, `--duckdb` and `--project` choice as `reconcile`. | 0 all ok, 2, 3 flagged |
| `key-check TABLE --key COLS [--join OTHER [--on A=B,...]]` | Is this a key? In one read-only query: how many key values repeat and how many rows they cover, the largest groups (sizes; key values only with `--include-samples`, `--top N`), the NULLs per key column and, with `--join`, how the join fans out and what it leaves unmatched each way. Offline with `--file NAME=FILE` or on a DuckDB database with `--duckdb PATH`, or on BigQuery with `--project`; `--sql-only`, `--dry-run`, `--max-bytes`, `-o`. | 0 a key (and the join repeats no row), 2, 3 not a key or over the byte cap |

**`--duckdb PATH` on `profile-table`, `reconcile`, `rules check` and `key-check`** runs these commands on a local DuckDB database file (`:memory:` for none, where the sides are queries), with the same optional `duckdb` command-line program as `q run --duckdb` (1.0 or newer; `--duckdb-cli PATH`, else `KUMOSQL_DUCKDB_CLI`, else `duckdb` on `PATH`; `--timeout SECONDS`, default 600). It cannot be combined with `--file`, `--project` or `--max-bytes`.

* **One backend.** These commands, `q run --duckdb` and the MCP tools below share one contained runner (the `kumosql-duckdb` crate): the generated query is checked as one read-only `SELECT`, translated from its parsed tree (a construct with no sound DuckDB form is refused by name), and run by the `duckdb` program on a database opened `-readonly`, with external access, extension loading and the network off, in a private folder with its home set there, killed at the time limit. The database file is never written. Profiles, reconciliations and key checks use the same generated queries as on BigQuery, so their numbers mean the same; a table is named `orders` or `main.orders`.
* **No bytes.** Local work has no estimate, no byte cap and no cost: `estimated_bytes` and `bytes_billed` are `null`, `--dry-run` prints the queries (translated when run) and runs none, and the result's `dialect` is `duckdb`.
* **Where DuckDB differs.** Quartiles are exact (as for local files). DuckDB raises on a standard deviation or quartile over NaN or infinity, so those statistics read the finite values and the profile says so. `--sample-percent` samples rows independently (Bernoulli) instead of BigQuery's block sampling, and the sample is random either way. Nested values are compared as DuckDB's JSON text, so a STRUCT with an `INTEGER` field on one side and a `DOUBLE` on the other differs even where BigQuery's JSON would agree. Types are DuckDB's (`VARCHAR`, `BIGINT`, ...).

#### One query run

| Command | What it does | Exit codes |
| --- | --- | --- |
| `q run FILE\|-` (alias `query run`) | Run one read-only `SELECT` the same way in PowerShell, cmd and bash. The SQL comes from a file or standard input: a UTF-8 or UTF-16 byte-order mark is removed, Windows line ends become `\n`, input that is not text is refused with the fix for the shell, and signs of garbling (U+FFFD, Windows-1252 mojibake, a `?` next to a letter piped by Windows PowerShell 5.1) are the first warnings. Standard output is exactly one line of ASCII JSON in a fixed shape (`status`, `exit_code`, `error`, `backend`, `rows`, `total_rows`, `truncated`, `bytes_estimated`, `bytes_accuracy` = `exact`/`upper_bound`/`lower_bound`/`unknown`, `within_cap`, `job_id`, `output`, `checked`, `not_checked`, `warnings`, ...); stderr is empty on success and one line on failure. Before any job: the read-only check, the BigQuery static checks (a reserved word as an alias, ...; `--no-preflight` skips them), unknown columns with `--schema-snapshot FILE`, the free dry run (statement type and estimate) and the byte cap (`--max-bytes 10GB`, passed as `maximumBytesBilled`). The rows go to `-o FILE` (`--format json\|csv`; default a new file in the temp folder), at most `--max-rows N`; `--summarize` adds column statistics and the first `--head N` rows within the hard `--summary-bytes` cap. `--dry-run` plans only. `--project`, `--location`, `--timeout`; `--file NAME=FILE` runs offline on local tables with the pure-Rust evaluator; `--duckdb PATH` runs on a DuckDB database file (see below). | 0, 1, 2, 3, 4, 5, 64 (see above) |

**`q run --duckdb PATH`** runs the same path (the same one-line summary, results file, `--dry-run`, `--summarize`, `--max-rows` and exit codes) on a local DuckDB database file instead of BigQuery, for tests and local copies of tables (`:memory:` for no file). KumoSQL builds no C code, so DuckDB is not linked in: this one option needs the **`duckdb` command-line program**, version 1.0 or newer ([install](https://duckdb.org/install)), on `PATH`, or named by `--duckdb-cli PATH` or `KUMOSQL_DUCKDB_CLI`. Nothing starts it without `--duckdb`; a missing or too old program is exit 64 with the fix. It cannot be combined with `--file`; `--project`, `--location` and `--max-bytes` do not apply (there is no estimate, so `bytes_*` and `within_cap` are `null`, and `backend` is `duckdb`).

* **Read-only, and no side effects.** The query must pass the read-only check (exactly one `SELECT`) before anything starts. The database file is opened `-readonly`; the session then sets `enable_external_access=false` (no file reads or writes, `COPY`, `ATTACH` or extension loading), turns extension auto-install and auto-load off (no network) and locks the configuration. The program runs in a private empty folder with its home set there (no `.duckdbrc`, no saved secrets or extensions), receives the SQL on standard input (never as an argument), and is killed at `--timeout` (exit 1, kind `timeout`).
* **Translated from the parsed query, never guessed.** The BigQuery SQL is rewritten for DuckDB from its syntax tree, and only constructs with a sound translation are allowed; anything else is refused by name (exit 2, `cannot run this query without changing its meaning: it uses ...`) before DuckDB sees it. Supported: `SELECT` (`DISTINCT`, `* EXCEPT/REPLACE`), tables, subqueries and `INNER`/`LEFT`/`RIGHT`/`FULL`/`CROSS JOIN` with `ON`/`USING`, `WHERE`, `GROUP BY` (expressions, positions, `ALL`), `HAVING`, `QUALIFY`, `WINDOW`, `ORDER BY`, `LIMIT`/`OFFSET`, `WITH`, `UNION`/`INTERSECT`/`EXCEPT` with `ALL` or `DISTINCT`, `CASE`, `CAST`/`SAFE_CAST`, `IN`, `BETWEEN`, `LIKE`, `EXISTS`, scalar subqueries, `EXTRACT` (`YEAR` ... `DAYOFWEEK`), and a list of functions (`COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, `COUNTIF`, `STRING_AGG`, `ANY_VALUE`, `ROW_NUMBER`, `RANK`, `LAG`, `LEAD`, `FIRST_VALUE`, `ROUND`, `COALESCE`, `IFNULL`, `IF`, `SAFE_DIVIDE`, `SUBSTR`, `CONCAT`, `LOWER`, `UPPER`, `TRIM`, `REGEXP_CONTAINS`, ...). Refused: `UNNEST`, `STRUCT` values, array subscripts, `INTERVAL`, `ARRAY_AGG`, `GREATEST`/`LEAST`, `LOG`, `DATE_TRUNC`, `FORMAT`, `PIVOT`, `TABLESAMPLE`, parameters, table functions (including DuckDB's file readers), pipe syntax and every function not listed.
* **BigQuery behaviour kept where DuckDB differs.** Float literals are `DOUBLE` (not `DECIMAL`); `/` and `MOD` by zero raise an error (DuckDB returns infinity or `NULL`); `ORDER BY` puts `NULL`s first when ascending and last when descending; `LIKE` escapes with a backslash; `CAST(x AS INT64)` rounds halves away from zero; `CONCAT` of a `NULL` is `NULL`; `SUBSTR` position 0 means 1; `DAYOFWEEK` is 1 for Sunday; the session time zone is UTC.
* **Results are written as the BigQuery backend writes them.** `DECIMAL` and 128-bit integers that do not fit 64 bits are exact text, `DATE`/`TIME`/`TIMESTAMP` are ISO 8601 text (UTC `Z` for `TIMESTAMPTZ`), `BLOB` is base64, non-finite floats are `"NaN"`/`"Infinity"`, and `STRUCT`/`LIST`/`MAP` are JSON (a `DECIMAL` inside one is a JSON number; the summary says so). `--dry-run` binds the query without running it, so an unknown column is exit 2 before any file is written.
* **Limits.** Types and result column names are DuckDB's (an integer literal is `INTEGER`, `SUM` of integers is `HUGEINT`, an unnamed expression has DuckDB's name, not `f0_`); a duplicate result name is allowed. Results can differ from BigQuery's where the two engines differ in a way not listed above (collation, floating-point rounding in aggregates, integer overflow at 32 bits for a small literal); use it for local copies and tests, not as proof of what BigQuery will return. Rows past `--max-rows` are streamed and counted, not kept.

#### BI workbooks, notebooks and the asset index

| Command | What it does | Exit codes |
| --- | --- | --- |
| `workbook show\|find\|tables FILE` | A Tableau workbook (`.twb`, `.twbx`) as compact text (`show [--sheet S] [--datasource D] [--max-chars N] [--sql-lines N]`), which sheets use a field and its formula (`find FILE FIELD [--datasource D]`) or who reads a warehouse table (`find FILE --table T`), and the tables each data source reads, custom SQL parsed (`tables`). `--json` everywhere. Only prints. | 0, 1 nothing matches, 2 |
| `workbook patch FILE rename-field\|swap-datasource\|set-color\|set-format ...` | Change a workbook in place at exact byte spans, then parse the result again and check the XML and the structured view changed exactly as intended: `rename-field FIELD NEW [--datasource]`, `swap-datasource DS [--project] [--dataset] [--billing-project] [--table OLD=NEW] [--column OLD=NEW]`, `set-color --color #rrggbb (--sheet S \| --field F --member M)`, `set-format FIELD FORMAT [--sheet]`. A preview with the diff unless `--apply` (edit FILE; a `.twbx` keeps every other member byte for byte) or `--output PATH` (a copy). `--json`, `--max-diff-lines`. | 0, 2, 3 refused (nothing written) |
| `notebook timeline FILE` | A Jupyter notebook as a timeline of cells, outputs and errors, each cut to a few lines with a note of what was cut, under the hard `--max-chars` cap: `--cells 3,7-12,40-`, `--errors-only`, `--source-lines`, `--markdown-lines`, `--output-lines`, `--json`. Only prints. | 0, 2 |
| `assets ingest dataform\|sql-jobs\|jobs\|workbooks\|notebooks\|boundary\|docs ...`, `assets refresh`, `assets sources` (alias `status`) | Build the local asset index (one JSON file; `--index FILE`, default `asset-index/assets.json` in the data folder): Dataform projects or compiled graphs (`--source-schema`, `--no-git`, `--scan DIR`), scheduled-job SQL folders (`--manifest`, `--project`, `--dataset`), job-history exports (`--covers P`, `--unavailable P=REASON`), workbooks, notebooks, boundary files and docs folders; `--hash-principals` stores job principals only as salted hashes. `refresh` reads every recorded source again. Writes only the index file. | 0, 2 |
| `assets writers\|readers\|freshness\|owner\|where-defined\|references ...` | One bounded JSON answer (about 2 KB, `--max-bytes`, `--offset`) that lists what it could not see: what writes a table, who reads it (`--since 90d`, `--outside-project`, `--no-code`), when it was last loaded and whether it is late, who owns it, which tables define a column (`--table`), every place a name is used (`--kind`, `--no-generated`, `--exact` for rename offsets). `--principals show\|redact\|hide`. Only reads. | 0, 1 unknown name, 2 no index |
| `rename-asset OLD NEW [OLD NEW ...] [--pairs FILE]` | Rename tables in SQLX, SQL, Malloy, notebooks, YAML, JSON, Markdown and generated files from the references the index recorded. `--plan` (the default; `-o PLAN.json` saves it) only reads; `--apply [PLAN]` writes every edit, all or nothing on each file's sha256, then checks; `--check [PLAN]` searches again and doubles as a CI check (`--root DIR` with names needs no index). `--edit-generated`, `--include-ambiguous`, `--edit-workbooks` (through the verified `swap-datasource` patch), `--rescan`, `--ignore-generated`, `--ignore-workbooks`, `--json`, `--limit`. | 0 planned / applied and clean / check passed, 1 old references left, 2, 3 refused |

#### Project files

| Command | What it does | Exit codes |
| --- | --- | --- |
| `sqlx-config show PROJECT 'PATHS where COND'` | The `.sqlx` files a where clause selects, with the config values of the paths named (default: type, name, tags, labels; `labels.KEY` is `bigquery.labels.KEY`). `--files GLOB`, `--limit N`, `--json`, `--command-file FILE\|-` (no shell can change the quotes). Only prints. | 0, 2 |
| `sqlx-config edit PROJECT 'EDIT where COND'` | Plan an edit (`tags += "x"`, `labels.team = "finance"`, ...) on every selected file, keeping every byte the edit does not change, and print a unified diff and a summary (`--stat`, `--context N`). A preview unless `--apply`; `--plan FILE` saves the plan with each file's sha256, and `--apply --plan FILE` writes exactly that plan, refusing any file that changed since. Assertion files only when the where clause names `type in (assertion)`. | 0, 2, 3 a file refused |
| `check-malloy PATH [--project DIR]` | Check a Malloy model offline: structural problems (a join `with` a source without `primary_key`, join cycles, duplicate names, undefined sources and fields) and, against the project's derived and declared grain, the saved data and join profiles, a `--schema-snapshot` and the declared columns, primary keys that are not the grain, `join_one` joins that fan out, missing columns and sums or averages of ratio columns. Each finding is contradicted, unconfirmed (with the `key-check` that would measure it) or confirmed. `--source-schema`, `--docs`, `--column-attributes` (with `--project`), `--assume-grain T=COLS`, `--profiles`, `--json`. | 0 nothing contradicted, 2, 3 something contradicted |
| `definition-conflicts --project DIR` | Business terms (column names) that models, or Malloy measures of the same name (`--malloy DIR`), define differently: the same name, a different number, with how the definitions differ and the saved equivalences that name them (`--equivalences FILE`, default the data folder's). `--include-keys`, `--variants`, `--term NAME`, `--limit N`, `--json`. Offline, read only. | 0, 2 |

#### Servers

| Command | What it does |
| --- | --- |
| `mcp [ROOT]` (or `--git URL [--branch B] [--refresh]`) | The read-only stdio MCP server (JSON-RPC 2.0, one message per line; logs on stderr): 24 bounded analyst tools over one loaded project (`describe_table`, `trace_column` hop by hop into scheduled jobs, `impact`, `find_existing`, `find_tables`, `compare_queries`, `check_query`, `profile_table` and `join_profile` (each also reads a table or two of a DuckDB database file inside the project folder, `duckdb=`: free, read-only, through the same `duckdb` program, a path outside the project refused before anything starts), `list_tables`, `clean_query`, `project_checks`, `rows_filtered`, `deployed_status`, the asset questions `writers`, `readers`, `freshness`, `owner`, `where_defined`, `references`, `check_malloy`, `crosswalk_lookup`, `rules_list`, `reconcile_summary`) plus the saved profiles as resources. `--source-schema`, `--schema-snapshot`, `--assume-grain TABLE=COL[,COL]`, `--column-attributes`, `--docs`, `--malloy`, `--boundary FILE` (trace into outside producers and list outside readers), `--job-sql PATH`, `--fetch-views-billed`, `--asset-index FILE` (answers the asset questions even with no project), `--principals redact\|show\|hide`, `--rules PATH`, `--reconcile-results PATH`, `--profiles`, `--duckdb-cli PATH` (the DuckDB program for `duckdb=`), `--cache-dir`, `--no-cache` (analyse cold every time), `--refresh-interval`, `--warm-wait`, `--offline`. Bad inputs fail at start. |
| `profile-mcp [--profiles DIR]` | Saved data profiles as read-only MCP resources (no tools, never queries anything). |
| `ui` | The local browser UI on `127.0.0.1` (Host/Origin checks, a per-process session token, no CORS). `--port N` (`0` picks one), `--print-port` (`PORT <n>` as the first stdout line), `--exit-on-stdin-close`, `--no-browser`, `--project DIR` or `--git URL [--branch] [--refresh]`, `--jobs FILE`, `--job-sql PATH` (with `--project`), `--home DIR`, `--offline`, `--verbose`. Names in the log are placeholders (`repo#1`, `branch#1`) by default and the private placeholder map is saved in the data folder (`redaction-map.json`); `--no-redact` (or `KUMOSQL_NO_REDACT=1`) logs real names locally instead (credentials are always removed, and the diagnostics report never carries names or the log of such a run). `--diagnose-repo URL [--branch B]` loads a repository once and prints a redacted report of every git call (bounded, git's output withheld; no server starts, exit 0 with the result in the report); `--lookup PLACEHOLDER` prints the real name behind `repo#1`, `model#417`... from that map (exit 1 when none is saved). |
| `smoke` | End-to-end smoke test of the UI server over the built-in fixture, fully offline (or `--repo URL [--branch B]`). `--work-dir`, `--keep`, `--timeout`, `--min-nodes`, `--forbid-dataset`, `--no-second-start`, `--second-start-limit SECONDS` (default 20 for a saved Git project), `--quiet`. `--browser auto\|msedge\|chrome\|chromium` or `--browser-path PATH` (or `KUMOSQL_SMOKE_BROWSER_PATH`) also opens every page, the graph views and every Settings section in a real, already installed Chromium-based browser (over the DevTools protocol; nothing is downloaded and no crate is added), failing on console errors, page errors, failed requests and HTTP 400+, with a screenshot per page in the work folder; `--page-timeout SECONDS` (default 90) limits each wait there, `--no-browser` forces the offline run. Without those options no browser is used. Git cannot use SSH during a `--repo` run (like a locked-down laptop) unless `--allow-ssh`; the block is given to that run's git calls only, never set in the environment. Exit 0 passed, 3 failed. |

Register the MCP server with a client as the command `kumosql mcp /path/to/project`, for example:

```json
{"mcpServers": {"kumosql": {"command": "kumosql", "args": ["mcp", "/path/to/project", "--offline"]}}}
```
