# Python bindings

The `kumosql` Python package runs the [`kumosql` command](cli.md)'s analyses in-process and returns each JSON document as a `dict`. It is a thin [PyO3](https://pyo3.rs) wrapper in [`bindings/python`](../bindings/python) over the `kumosql_api` library functions that the binary calls. It has the same offline guarantee: the package opens no network connection, sends no telemetry, writes no files, and is built without the BigQuery HTTPS transport.

## Install

Wheels are `abi3` wheels: one per platform covers CPython 3.9 and newer. They are built for Linux x86_64 and arm64 (manylinux 2.28), macOS Apple silicon and Intel, and Windows x86_64.

```sh
pip install kumosql
```

The package is installable from PyPI once it is published there. Until then, each [GitHub release](https://github.com/wojoe-444/KumoSQL-Rust/releases) has the wheels (`kumosql-<version>-cp39-abi3-<platform>.whl`) and the sdist (`kumosql-<version>.tar.gz`), which you can install with `pip install <file>`. Building from the sdist or from a checkout needs Rust 1.90 or newer:

```sh
pip install maturin
cd bindings/python
maturin build --release
pip install target/wheels/kumosql-*.whl
```

## Use

Pass SQL or SQLX strings directly. To read a query from stdin, pass `sys.stdin.read()` in its place. No project or file is required.

```python
import kumosql

sql = 'config { type: "view" } SELECT id FROM ${ref("items")} WHERE id > 2'
print(kumosql.format_sql(sql)["sql"])
print(kumosql.rewrite(sql)["status"])
print(kumosql.check(sql)["findings"])
print(kumosql.lineage(sql)["columns"])
print(kumosql.prove("SELECT 1 + 2 AS n", "SELECT 3 AS n")["status"])
print(kumosql.query_containment(sql, "SELECT id FROM items")["status"])
```

The [inline query guide](cli.md#inline-queries) describes SQLX limits and report fields. For `prove` and `query_containment`, read `assumptions` before relying on the verdict. Use `same_tie_breaking=True` only if both queries break ordering ties identically.

For an unsaved Malloy document, pass its text and optionally a mapping of other relative `.malloy` names to their contents.

```python
import kumosql

buffers = {"shared/orders.malloy": "source: orders is bigquery.table('demo.ds.orders')"}
text = 'import "shared/orders.malloy"\nrun: orders -> { aggregate: n is count() }'
model = kumosql.read_malloy_text(text, buffers=buffers)
fields = kumosql.resolve_fields_text(text, "orders", ["amount"], buffers=buffers)
report = kumosql.serve_text(
    text, "order_counts", buffers=buffers, equivalence=True,
    target_sql="SELECT COUNT(*) AS n FROM demo.ds.orders",
)
```

The main document defaults to `name="main.malloy"`. Imports only see the supplied documents, with the same [limits and evidence rules as the CLI](cli.md#malloy-from-text-or-stdin). All three functions accept an optional `schema` file. File-based `serve` also accepts `target_sql` when `project` is omitted.

For local projects and folders, pass their paths.

```python
from pathlib import Path
import kumosql

actions = kumosql.load_actions(Path("my_dataform_project"))
paths = kumosql.resolve_fields("models", "orders", ["regions.region_label", "customer.zip"],
                               schema="schema.json")
for result in paths["results"]:
    print(result["path"], result["status"], result["reason"])
```

| Function | Same as |
| --- | --- |
| [`fix_sql(sql, rules=(), *, schema=None, schema_text=None, unique_keys=None)`](sqlfluff-fixes.md) | `kumosql fix SQL [--rule CODE] [--schema FILE] [--unique-keys JSON]` |
| `format_sql(sql)` | `kumosql format SQL` |
| `rewrite(sql, rules=(), *, schema=None, schema_text=None, facts=None, contracts=None)` | `kumosql rewrite SQL [--rule NAME]... [--schema FILE] [--facts FILE] [--contracts FILE]` |
| `prove(left, right, *, same_tie_breaking=False, contracts=None, schema=None)` | `kumosql prove LEFT RIGHT [--same-tie-breaking] [--contracts FILE] [--schema FILE]` |
| `replay(record, *, contracts=None, schema=None)` | `kumosql replay RECORD [--contracts FILE] [--schema FILE]` |
| `prove(..., record=PATH)` | `kumosql prove ... --record FILE` (writes a replayable record; opt-in) |
| `reduce(..., work_budget=, max_attempts=, resume=, proof_cache=)`, `minimize(..., work_budget=, proof_cache=)` | `--work-budget`, `--max-attempts`, `--resume`, `--proof-cache` ([budgets and cache](proof-records.md)) |
| `minimize(..., admit=)`, `reduce(..., admit=)`, `verify(..., admit=)`, `apply_plan(..., admit=)`, `plan_refactor(..., admit=)` | `--admit CATEGORIES` (`"universal,execution"` admits the `stable_query` assumption of `CURRENT_DATE`-style calls; [execution admission](cli.md#reduce-and-minimize-execution-admission)) |
| `reduce(..., stand_ins=[path])`, `verify(..., stand_ins=)`, `apply_plan(..., stand_ins=)`, `plan_refactor(..., stand_ins=)` | `--stand-ins PATH` (`kumosql/stand-in/v1` contract files or folders; readers move only with `admit="data"`; [stand-in contracts](cli.md#reduce-verify-and-apply-plan-stand-in-contracts)) |
| `reduce(..., migrate_assertions=True)` | `kumosql reduce ... --migrate-assertions` ([inline assertions of an intermediate](upstream/docs/project-reduction.md)) |
| `verify(base, head, keep, keep_file=None, usage=None, keep_assertions=False, repo=None, compiled=None, timeout_seconds=None, head_compiled=None)` | `kumosql verify` (each side a folder or a git revision) |
| `apply_plan(project, plan, keep=None, ..., stand_ins=None, write=False)` | `kumosql apply-plan` (`plan` is a `dict` or JSON text; `stand_ins` are contract files or folders; nothing is written unless `write=True`) |
| `plan_refactor(project, keep, *, usage=None, admit=None, stand_ins=None, cube_request=None, existing_schemas=None, existing_names=None, existing_tags=None, conventions=None, schedules=None, ...)` | `kumosql plan-refactor` (a dry run that never writes; `["plan"]` goes to `apply_plan`, see [plan-refactor](stacked-transformations.md#plan-refactor)) |
| `check(sql)` | `kumosql check SQL` |
| `lineage(sql)` | `kumosql lineage SQL` |
| `query_containment(narrow, broad, *, set=False, same_tie_breaking=False)` | `kumosql query-containment NARROW BROAD [--set] [--same-tie-breaking]` |
| `load_actions(dir, schema=None)` | `kumosql actions <dir> [--schema FILE]` |
| `lineage(*, compiled_graph, jobs=None, schema=None)` | `kumosql lineage --compiled-graph FILE [--jobs PATH] [--schema FILE]` |
| `read_malloy(dir, schema=None)` | `kumosql malloy <dir>` |
| `resolve_fields(dir, source, paths, schema=None)` | `kumosql malloy resolve <dir> <source> <path>...` |
| `transforms(dir, table=None, schema=None)` | `kumosql transforms <dir> [--table NAME]` |
| `serve(run_file, target, project=None, equivalence=False, synthetic=False, schema=None)` | `kumosql serve <run-file> --target <TABLE> [--project DIR] [--equivalence] [--synthetic]` |
| `containment(profiles, a, b, schema=None)` | `kumosql containment <profiles> <A> <B>` |
| `to_sqlx(path=None, *, sql=None, project=None, conventions=None, documented_keys=())` | `kumosql to-sqlx [<sql-file>] [--project DIR]` (pass either a path or input text; returns files and warnings without writing files; `project` makes the models follow a Dataform project) |
| `scan_tableau(path)` | `kumosql assets tableau <path>` |
| `scan_notebook(path)` | `kumosql assets notebook <path>` |
| `catalog_import(paths)` | `kumosql catalog import <path>...` (one path or a list; OpenMetadata JSON or YAML files or folders, read locally) |
| `change_report(base, head, schema=None, *, repo=None, usage=())` | `kumosql change-report <base> <head> [--repo DIR] [--usage FILE]...` |

The project functions `actions`, `transforms`, `untangle`, `change_report` and `reduce` take optional `compiled=` (or `base_compiled=`, `head_compiled=`, `compare_compiled=`) paths to a `dataform compile --json` file, like the CLI `--compiled` flag. So do `shared_models`, `overlap`, `rollups`, `consolidate`, `view_candidates`, `repeated_work`, `advisor`, `table_profile`, `duplicate_drift`, `metric_candidates`, `metric_diff` and `incremental` (`compiled=` is ignored by `table_profile(sql=...)`, `view_candidates(workload=...)` and `incremental(sqlx=...)`, which have no project). Their results carry a `resolution` count of actions read from the graph versus raw SQLX. `shared_models(..., tiers=True)` is the CLI `--tiers`: it proves each extractable group and returns them proved first, then conditional ones ranked by their `unlockers` (see [proof routes, tiers and unlockers](refactor.md#proof-routes-tiers-and-unlockers)). `shared_models(..., near_duplicates=True)` is the CLI `--near-duplicates`: it adds `near_duplicate_groups`, a shared superset model per near-duplicate cluster with every thin caller proved (see [near-duplicate supersets](refactor.md#near-duplicate-supersets)). `minimize(..., factor=True)` and `reduce` also factor near-duplicate supersets and merge tables onto proven supersets. `consolidate(..., admit="universal,execution", migrate_assertions=True, usage=[...], allow_delete=[...])` takes the CLI's `--admit execution`, `--migrate-assertions`, `--usage` and `--allow-delete` (see [consolidate and assertions](refactor.md)).

| `mcp_tools()` | `kumosql mcp tools` |
| `capabilities()` | `kumosql capabilities` |
| `usage(files)` | `kumosql usage` |
| `repeated_work(project_dir, ...)` | `kumosql repeated-work` |
| `infer_schema(project_dir, schema=None)` | `kumosql infer-schema` |
| `metric_definition(project_dir, ...)` | `kumosql metric-definition` |
| `metric_candidates(project_dir, ...)` | `kumosql metric-candidates` (no config file: pass thresholds and `abbreviations` directly) |
| `metric_proof(project_dir, left=..., right=..., top=None, tolerance=None, snapshot=None)` | `kumosql metric-proof` |
| `metric_consistency(project_dir, top=None, min_score=None, prove=False, max_proofs=None, max_age_days=None, as_of=None, baseline=None, fail_on=(), data_dir=None)` | `kumosql metrics consistency` (JSON only, no config file; a tripped gate is `document["gate"]["tripped"]`, where the command line exits with status 3) |
| `metric_acknowledge(project_dir, left=..., right=..., explanation=..., evidence=None, renew=False, as_of=None, data_dir=None)` | `kumosql metrics acknowledge` (writes `crosswalk.json` in `data_dir`) |
| `metric_diff(project_dir, left=..., right=...)` | `kumosql metric-diff` (JSON only) |
| `duplicate_drift(project_dir, timeout_seconds=None)` | `kumosql duplicate-drift` |
| `job_lineage_compare(project_dir, job_lineage, mapping=None, window_start=None, window_end=None, examples=None)` | `kumosql job-lineage-compare` |
| `mcp_call(project_dir, tool, arguments=None, schema=None)` | `kumosql mcp call <project-dir> <tool> [--arguments FILE]` |
| `facts(project_dir, schema=None)` | `kumosql facts <project-dir>` |
| `checks(contracts, schema=None)` | `kumosql checks <contracts>` |
| `business_checks(request)` | `kumosql business-checks <request>` (a path, or a request `dict`) |
| `cube_plan(request)` | `kumosql cube-plan <request>` (a path, or a request `dict`) |
| `json_schema(command)` | `kumosql schema <command>` |

Paths are `str` or any `os.PathLike`. `kumosql.__version__` is the version every document carries in `kumosql_version`. `kumosql.COMMANDS` lists the names `json_schema` takes. The package ships type annotations (`py.typed`).

### Assets, change reports and local tools

```python
import kumosql

reads = kumosql.scan_tableau("sales.twb")["references"]
notebook = kumosql.scan_notebook("sales.ipynb")
changes = kumosql.change_report("base", "head")["changes"]
schemas = {t["name"]: t["inputSchema"] for t in kumosql.mcp_tools()["tools"]}
result = kumosql.mcp_call("dataform", "describe_table", {"table": "summary"})["result"]
```

`semantic_parity` and `reconcile_sql` take `known_differences` (a path to a [known-differences file](known-differences.md)), `old_model` and `new_model`. `semantic_parity` also takes `model`, `replaces`, `project`, `base`, `head`, `repo`, `compiled`, `inline_left` and `inline_right` to compare models of a project by name (see [semantic-parity: models by name](cli.md#semantic-parity-models-by-name)); `legacy_sql` is then left out.

Both scans accept one file or a folder and use the `assets` schema. Look at `unknown` for gaps. Notebook scans inspect SQL magic cells without running them. The `change-report` document compares two Dataform folders or git revisions without editing either one. A revision is read with the local `git` program, read-only (see [comparing git revisions](cli.md#comparing-git-revisions)); `untangle` takes `compare` and `repo` the same way. `change-report`, `untangle` and `cube_plan` take `stats`, `dry_run_bytes`, `slot_ms_per_gb`, `usd_per_tb` and `usd_per_slot_hour` for [cost estimates](cost-estimates.md). `untangle` also takes `group_by`, `top` (or `all_findings=True`), `min_nodes`, `kinds`, `suppressions` and `today`, and the config keys `tag_groups` and `score_weights` as arguments, because Python does not read `kumosql.yaml` (see [untangle](cli.md#untangle-groups-axes-and-noise-control)); the default is the top 50 findings. Pass a dictionary of JSON arguments to `mcp_call`. The default is an empty object. The `mcp-tools` and `mcp-call` documents cover only the [local tool subset](cli.md#discover-and-call-local-mcp-tools). Calls never start a server or use saved profiles or crosswalks. Successful answers can include project SQL expressions.

The [proof and check walkthrough](prove-and-checks.md) uses inline queries and a contract manifest with both Python and the CLI.

Each call releases the GIL while the analysis runs, so other threads keep running.

### Column lineage

Use a local compiled Dataform graph, optionally with a job history export, manifest or job folder. A manifest also reads the scripts it names. The [CLI guide](cli.md#kumosql-lineage---compiled-graph-file---jobs-path) explains the fields and input formats. Reports may include SQL expressions and filter values.

```python
import kumosql

report = kumosql.lineage(compiled_graph="graph.json", jobs="history.json")
if not report["complete"]:
    print(report["gaps"])
for row in report["column_lineage"]:
    print(row["node"], row["column"], row["sources"])
schema = kumosql.json_schema("lineage")
```

## Same documents as the command

Each function builds the same `kumosql_api::Request` that the binary builds from its arguments and runs it with `kumosql_api::run`, the function the binary calls. That returns the exact text the binary prints (compact form). The package parses it with `json.loads`, so each dict has the binary's keys, in the binary's order (`schema` and `kumosql_version` first), with the same values. Integers keep full precision. The [CLI guide](cli.md) describes each document, its JSON Schema, and the determinism and versioning rules. They apply unchanged.

The test suite in `bindings/python/tests` checks this. It runs every function and the `kumosql` binary on the CLI fixtures, compares the results (including key order), and also compares the error documents.

## Errors

Where the binary prints a `kumosql/error/v1` document, the function raises `kumosql.KumoSQLError`, a `ValueError` subclass. Its `kind` and message are the document's `error.kind` and `error.message`. A panic inside an analysis becomes `KumoSQLError` with kind `internal` and never crashes the interpreter. Its message is not printed unless `KUMOSQL_DEBUG_PANIC=1` is set when the module is imported; then Rust prints it to stderr, and it can quote SQL or data (see [debugging a panic](cli.md#debugging-a-panic)). Messages name files by their last path part and never include file contents or SQL. Because the messages are the command's, a few of them name its flags, such as `--target`.

## Develop

The bindings crate is its own Cargo workspace with its own `Cargo.lock`, which is excluded from the root workspace, so the root `cargo` commands never need Python. To check it:

```sh
cd bindings/python
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked          # links libpython; it must be findable at run time
maturin develop              # in a virtual environment with maturin and pytest
cargo build --locked -p kumosql-cli --manifest-path ../../Cargo.toml
pytest
```

The tests compare against the binary from `KUMOSQL_BIN`, or else from `target/debug` or `target/release`. They skip the comparisons when no binary of the same version is found. With `KUMOSQL_REQUIRE_BIN=1`, which CI sets, a missing binary fails the tests instead.

## Releases

The Python package version is the `version` in `bindings/python/Cargo.toml`. It cannot inherit the workspace version, so **every version bump must change it along with `[workspace.package] version` in the root `Cargo.toml`**. Then run `cargo check` (without `--locked`) in `bindings/python` so that its `Cargo.lock` records the new versions of the path dependencies, and commit that file. `cargo test` in `bindings/python`, the Python tests and the wheels workflow fail when the versions differ.

[`.github/workflows/wheels.yml`](../.github/workflows/wheels.yml) checks the bindings on every pull request. It builds wheels and the sdist for changes to `bindings/`, the wheel workflow or workspace and crate manifests, and on main, manual runs and release tags. It installs each wheel the runner can execute and runs the tests on Python 3.9 and 3.13. On a `v*` tag, it checks that the tag matches the version, attaches the wheels and the sdist to the GitHub Release (alongside the binaries from `release.yml`), and publishes to PyPI only when the repository variable `PYPI_PUBLISH` is `true`. To enable publishing, add a trusted publisher for the `kumosql` project on PyPI, with workflow `wheels.yml` and environment `pypi`, then set the variable.
