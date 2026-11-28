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
cargo build --release          # the binary is target/release/kumosql
cargo install --path crates/kumosql-cli
```

The workspace is pure Rust (no C build dependencies) and builds on Rust 1.80 or newer. Cryptography (the RS256
service-account signer), the IANA time-zone database and BIGNUMERIC arithmetic are pure-Rust crates (`rsa`,
`chrono-tz`, `num-bigint`), so no OpenSSL, `ring`, system tz files or C compiler are involved; the only platform
library used is the TLS stack of the opt-in HTTPS transport (`reqwest`'s default TLS: SChannel on Windows, OpenSSL on
Linux).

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

# Run a query on local data
kumosql eval "SELECT status, COUNT(*) AS n FROM shop.orders GROUP BY status" --table shop.orders=orders.csv

# The agent-facing MCP server and the local browser UI
kumosql mcp path/to/project
kumosql ui --project path/to/project
```

## The `kumosql` command line

Every tool lives behind one binary, `kumosql <COMMAND>`. `kumosql --help` lists the commands and
`kumosql <COMMAND> --help` a command's options; `--help` only prints text and never does any work.

### Inputs

* **SQL arguments** (`lift-subqueries`, `prove-*`, `rewrite-sql`, `dry-run`, `eval`) take a `.sql`
  or `.sqlx` file, `-` for standard input, or the SQL text itself
  (`kumosql prove-sql-smt "SELECT 1" "SELECT 1"`).
* **Projects** are a Dataform project folder, a folder of `.sql` files, or the JSON of
  `dataform compile --json`. Source columns can be declared with `--source-schema FILE`
  (`{"p.d.t": {"id": "INT64"}}`, JSON or YAML).
* **JSON output**: commands that report structured results print JSON (pretty-printed, keys in a
  stable order); the text-first commands take `--json` (`lift-subqueries`, `prove-sql-equivalent`,
  `rewrite-sql`, `dry-run`, `eval`, `incremental-report`, `scopes fields`). Progress and
  diagnostics go to standard error, so standard output is always one document.

### Exit codes

| Code | Meaning |
| --- | --- |
| `0` | Success: proven, verified, unchanged, every row matched or explained, the gate passed. |
| `2` | An error (invalid arguments, unreadable input, a parse error), or a proof that was not found: disproven, a counterexample, or unknown. |
| `3` | A check the command ran did not pass: a release gate failed, a rewrite or refactor is unproven, a proof holds only under conditions, rows are unexplained, rules are stale, a byte cap was exceeded, outputs differ. |
| `4` | Idempotence failed: running the rewrite rules on their own output changed it again. |

### Safety defaults

* **Nothing reaches the network unless a flag asks for it.** BigQuery is contacted only with an
  explicit `--project` (`dry-run`, `profile-table`, `reconcile`, `rules check`) or
  `--planner-project` (`rewrite-sql`); the Dataform API only with `workflow-configs --project`;
  git remotes only with `--git` / `--repo`. Every BigQuery query is one read-only `SELECT`, dry-run
  first and refused over the byte cap (`--max-bytes`, else Settings). `mcp --offline` and
  `ui --offline` turn the opt-in calls off entirely.
* **Nothing edits a project folder** except `reduce-project --write`, which applies a patch only
  when the reduction verified. `-o/--output`, `--patch`, `--csv`, `--comment-out` and friends write
  only the file you name.
* **Saved state lives in KumoSQL's data folder** (`KUMOSQL_HOME`, else the platform data
  directory): scopes, refactor choices, equivalences and data profiles. Point `KUMOSQL_HOME` at a
  scratch folder to keep a run isolated.

### Commands

#### SQL and proofs

| Command | What it does | Exit codes |
| --- | --- | --- |
| `lift-subqueries SQL [-o FILE] [--report] [--json]` | Lift `FROM`/`JOIN` subqueries into CTEs (scripts and SQLX included). The output is withheld when a statement cannot be lifted. | 0 lifted, 2 failed |
| `prove-sql-equivalent LEFT RIGHT` | Conservatively prove two queries, scripts or SQLX files equivalent. `--respect-row-order`, `--schema FILE`, `--verifier-sql FILE` (bag-comparison SQL), `--conditional` (NOT NULL / unique / foreign-key conditions with check queries), `--explain-difference` (a verified "equivalent except when P"), `--emit-rule [--rule-name N] [--rule-output FILE]` (P as a known-difference rule for `reconcile`), `--json`. | 0 proven, 2 not proven, 3 conditional |
| `prove-sql-smt LEFT RIGHT` | The constraint-based prover, printing JSON (status, reason, assumptions, conditions, a checked counterexample). `--schema`, `--conditional`, `--explain-difference`, `--respect-row-order`. | 0 proven, 2 not proven, 3 conditional |
| `rewrite-sql SQL -r RULE [-r RULE ...]` | Apply rewrite rules and verify every step. `--list-rules`; `-r canonical` runs every rule that can run together in a fixed-point order. `-o FILE`, `--check-idempotence`, `--allow-unproven`, `--synthetic-check --synthetic-schema FILE [--synthetic-seeds N]` (local evidence from the pure-Rust evaluator), `--planner-project P [--planner-location L] [--planner-compiled-original F --planner-compiled-rewritten F]` (opt-in BigQuery planning check), `--json`. | 0 proven or unchanged, 2 a rule failed, 3 unproven, 4 not idempotent |
| `evidence-summary PATH... -r RULE` | The anonymized share of changed outputs with useful evidence over files or folders (no file names or SQL are printed). `--min-changed N` withholds small percentages. | 0, 2 no files |
| `dry-run SQL --project P [--rewritten SQL] [--location L] [--json]` | A free BigQuery dry run: planning, bytes estimate and output schema; with `--rewritten`, whether both plan with the same schema. Rows are never compared; SQLX is refused before anything is sent. | 0 planned (same schema), 2 not |
| `eval SQL [--table NAME=FILE]... [--tables FILE] [--time-zone TZ] [--json]` | Run a GoogleSQL query with the pure-Rust evaluator over local `.csv`/`.tsv`/`.json`/`.jsonl` tables (types inferred). | 0, 2 analysis or runtime error, 3 unsupported (the evaluator declines rather than guess) |

#### Pipelines and change reports

| Command | What it does | Exit codes |
| --- | --- | --- |
| `pipeline-report ROOT` (or `--git URL [--branch B] [--refresh]`) | The whole-pipeline report: models, sources, order, cycles, reads and writes, dead columns, column lineage, diagnostics, graph, completeness and coverage. `--source-schema`, `--observed-reads FILE`, `--scope NAME`, `-o FILE`. `--assess drop_column\|rename_column\|change_expression\|drop_table --target T` lists what a change affects (`safe_to_delete` is never claimed). `--sample-impact N [--seed S]` writes a review sheet; `--verdicts FILE` scores it. Release gates: `--min-coverage`, `--min-columns-traced`, `--min-accuracy`, `--min-precision`, `--min-recall`, `--min-sample-size`, `--require-complete`, `--thresholds FILE`. | 0, 2, 3 gate failed |
| `compare-outputs compare\|fingerprint\|drilldown ROOT` | BigQuery SQL comparing every model's output before and after a refactor (`--after-root`, `--before-/--after-project`, `-dataset`, `-dataset-suffix`, `-table-prefix`, `-table-suffix`, `--models`, `--ignore-column`, `--normalize COL=TEMPLATE`, `--where MODEL=PREDICATE`; `fingerprint --side`, `drilldown --model M --keys K --columns C --limit N`). | 0, 2 |
| `compare-outputs summarize RESULTS [AFTER]` | Summarise the exported results (or two saved fingerprint snapshots) per model. | 0 all match, 2 no rows, 3 a model differs |
| `incremental-report ROOT [--seeds N] [--limit N] [--source-schema FILE] [--json]` | Check each incremental model against its full refresh under the append-only, late-and-duplicate and mutable contracts (evaluator-backed counterexample search). | 0, 2 |
| `change-report BASE HEAD` | Behavior, cost and consumer changes between two snapshots, with each model's evidence label. `--cost FILE`, `--base-source-schema`, `--head-source-schema`, `--scope`, `--no-overlaps`, `--explain-differences`, `--title`, `-o`. | 0, 2 |
| `ci-check REPORT` | Render a change report (`-` for stdin) as a check JSON (`--check-out FILE`) and a Markdown comment (`--comment-out FILE`). `--fail-on-unproven`. | 0, 3 failure with `--exit-code` |
| `scopes list\|add\|remove\|fields` | Saved scopes: `add NAME --field FIELD=V1,V2` or `--rule JSON` / `--rule-file FILE` (nested `all`/`any`/`not`), `--applies-to`; `fields [--root ROOT] [--observed-reads FILE]` lists the fields a rule can use. | 0, 2 |
| `workflow-configs GIT_URL` | Dataform workflow configurations (production schedules) of the repository linked to a git remote: offline from a saved listing (`--from-json FILE [--repo NAME]`), or from the Dataform API with `--project P [--location L]`. `--csv FILE`, `--production-release`. | 0, 2 |

#### Verified refactors

Every move is kept only when each observable output is proved equal; results are previews and patches.

| Command | What it does | Exit codes |
| --- | --- | --- |
| `prove-tables LEFT RIGHT --project DIR [--no-conditional]` | Prove two models of a project return the same rows (layer by layer, then inlined). | 0 equivalent, 2 not proven, 3 conditional |
| `consolidate-tables DIR TARGET TABLE... [--stable-selection]` | Fold intermediate tables into a target and prove the target unchanged; refused (with the outside readers) when another model still reads a folded table. | 0 proven, 2 refused or error, 3 unproven |
| `equivalence list\|add\|remove` | Saved column equivalences (`equal`, the only status a proof may assume) and crosswalk records (`differs`, `missing`): `add LEFT RIGHT [L=R ...] [--whole] [--status S] [--explanation] [--evidence] [--verified-at]`, `list [--status] [--table] [--column]`, `remove RIGHT [--left] [--status]`. | 0, 2 |
| `refactor DIR [--protect M] [--editable M] [--protect-scope S] [--editable-scope S] [--save]` | Search proved-safe moves (drop, merge, inline, rewrite) and print the Pareto front over complexity and model count. `--save` keeps the choices in the data folder. `--max-states`, `--max-seconds`. | 0, 2 |
| `minimize-tables CASE.json` | The lowest-complexity table set keeping every protected table (`{"tables", "protected", "sources", "dialect", "incremental"}`; `-` for stdin). `--max-seconds`. | 0, 2 |
| `reduce-project DIR --keep NAME...` | The smallest project that still produces the kept outputs, as a proved patch: `--patch FILE` (`-` for stdout), `--keep-assertions`, `--strict`, `--drop-only`, `--no-factor`, `--table-type view\|table`, `--max-seconds`. **`--write` is the only option that edits a project folder**, and only when the reduction verified. | 0 verified, 2, 3 not verified |
| `shared-model DIR [GROUP] [--name N] [--kind view\|table] [--patch FILE] [--min-nodes N]` | List CTEs repeated across models, or the checked patch that moves one into a shared model (apply it with `git apply`). | 0 proven, 2, 3 not proven |

#### Data, profiles and reconciliation

| Command | What it does | Exit codes |
| --- | --- | --- |
| `profile-table [TABLE] --file FILE` or `--project P` | Row count and per-column nulls, distinct values, min/max/mean, quartiles, string lengths and top values; saved under `data-profiles` for agents (`--name`, `--no-save`, `--profiles DIR`). `--format summary\|json`, `-o`, `--columns`, `--exclude`, `--sample-percent`, `--row-filter`, `--top-values`, `--no-values`, `--approximate`, `--dry-run`, `--max-bytes`. | 0, 2, 3 over the byte cap |
| `reconcile --left L --right R --key K` | Compare two tables (names, `.sql` files or `SELECT` queries) joined on a key in one read-only query: keys only on each side, NULL-safe value mismatches with float tolerances (`--float-tolerance`, `--float-relative`, `--tolerance COL=ABS[:REL]`), crosswalks (`--map`), known-difference rules (`--rules FILE`), `--ignore`, `--include-samples`. Run offline with `--file NAME=FILE`, or on BigQuery with `--project`. `--sql-only`, `--dry-run`, `-o`. | 0 all matched or explained, 2, 3 unexplained rows or over the byte cap |
| `rules list --rules FILE` / `rules check --rules FILE ...` | Print known-difference rules, or re-run them on current data and flag rules that no longer explain any row or grew beyond `--growth-factor` / `--min-growth`. | 0 all ok, 2, 3 flagged |

#### Servers

| Command | What it does |
| --- | --- |
| `mcp [ROOT]` | The read-only stdio MCP server (JSON-RPC 2.0, one message per line; logs on stderr): 14 bounded tools over one loaded project plus the saved profiles as resources. `--source-schema`, `--schema-snapshot`, `--assume-grain TABLE=COL[,COL]`, `--column-attributes`, `--docs`, `--malloy`, `--profiles`, `--cache-dir`, `--no-cache`, `--refresh-interval`, `--warm-wait`, `--offline`. |
| `profile-mcp [--profiles DIR]` | Saved data profiles as read-only MCP resources (no tools, never queries anything). |
| `ui` | The local browser UI on `127.0.0.1` (Host/Origin checks, a per-process session token, no CORS). `--port N` (`0` picks one), `--print-port` (`PORT <n>` as the first stdout line), `--exit-on-stdin-close`, `--no-browser`, `--project DIR` or `--git URL [--branch] [--refresh]`, `--jobs FILE`, `--home DIR`, `--offline`, `--verbose`. |
| `smoke` | End-to-end smoke test of the UI server over the built-in fixture, fully offline (or `--repo URL [--branch B]`). `--work-dir`, `--keep`, `--timeout`, `--min-nodes`, `--forbid-dataset`, `--no-second-start`, `--quiet`. Exit 0 passed, 3 failed. |

Register the MCP server with a client as the command `kumosql mcp /path/to/project`, for example:

```json
{"mcpServers": {"kumosql": {"command": "kumosql", "args": ["mcp", "/path/to/project", "--offline"]}}}
```
