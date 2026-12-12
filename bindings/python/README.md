# kumosql for Python

Offline JSON reports on inline SQL and SQLX, Dataform projects, Malloy models, Malloy serving and saved data profiles, as Python dicts.

This package is a thin [PyO3](https://pyo3.rs) wrapper over the [`kumosql` command](https://github.com/wojoe-444/KumoSQL-Rust/blob/main/docs/cli.md). Each analysis returns the same report as the matching command, including `schema` (`kumosql/<command>/v1`) and `kumosql_version`. `json_schema(command)` returns the JSON Schema itself, without the report envelope.

Everything runs on your machine. The package opens no network connection, sends no telemetry and writes no files. It reads local inputs, including scripts referenced by job manifests, and is built without the BigQuery HTTPS transport.

## Install

Wheels are built for CPython 3.9 and newer (one `abi3` wheel per platform) on Linux x86_64 and arm64 (manylinux 2.28), macOS Apple silicon and Intel, and Windows x86_64.

From PyPI, once the package is published there:

```sh
pip install kumosql
```

From a [GitHub release](https://github.com/wojoe-444/KumoSQL-Rust/releases): download the wheel for your platform (`kumosql-<version>-cp39-abi3-<platform>.whl`) and install the file:

```sh
pip install kumosql-0.3.0-cp39-abi3-manylinux_2_28_x86_64.whl
```

From source, with Rust 1.90 or newer:

```sh
pip install maturin
cd bindings/python
maturin build --release
pip install target/wheels/kumosql-*.whl
```

## Example

Pass a string directly, or pass `sys.stdin.read()` to analyze piped text.

```python
import kumosql

sql = 'config { type: "view" } SELECT id FROM ${ref("items")} WHERE id > 2'
print(kumosql.format_sql(sql)["sql"])
print(kumosql.rewrite(sql)["sql"])
print(kumosql.check(sql)["findings"])
print(kumosql.lineage(sql)["columns"])
print(kumosql.prove("SELECT 1 + 2 AS n", "SELECT 3 AS n")["status"])
print(kumosql.query_containment(sql, "SELECT id FROM items")["status"])
```

Comparisons cover query bodies with literal references as written. Read `assumptions` before relying on the result. Both comparisons accept `same_tie_breaking=True` to assume ties break identically in both queries. This is off by default. For set containment, pass `set=True` to ignore duplicates. The [inline query guide](https://github.com/wojoe-444/KumoSQL-Rust/blob/main/docs/cli.md#inline-queries) describes the SQLX limits.

You can also analyze local projects.

```python
from pathlib import Path
import kumosql

doc = kumosql.load_actions(Path("my_dataform_project"))
assert doc["schema"] == "kumosql/actions/v1"
for action in doc["actions"]:
    print(action["name"], action["type"], action["unresolved_refs"])
for gap in doc["unknown"]:
    print("not read:", gap["file"], gap["reason"])

try:
    kumosql.read_malloy("no_such_folder")
except kumosql.KumoSQLError as error:
    print(error.kind, error)  # not_found the models folder no_such_folder does not exist
```

## Functions

Paths accept `str` or any `os.PathLike` (such as `pathlib.Path`). Each function returns a `dict`.

| Function | Command | Document |
| --- | --- | --- |
| `load_actions(dir, schema=None)` | `kumosql actions` | `kumosql/actions/v1`: one record per Dataform action |
| `lineage(sql)` | `kumosql lineage SQL` | `kumosql/lineage/v1` with query tables, output columns and row conditions |
| `lineage(*, compiled_graph, jobs=None, schema=None)` | `kumosql lineage` | `kumosql/lineage/v1` with column sources, job writers and gap counts |
| `read_malloy(dir, schema=None)` | `kumosql malloy` | `kumosql/malloy/v1`: one record per Malloy source |
| `resolve_fields(dir, source, paths, schema=None)` | `kumosql malloy resolve` | `kumosql/malloy-resolve/v1`: whether each field path resolves. Pass a nonempty sequence such as `["regions.name"]`, not a single string |
| `transforms(dir, table=None, schema=None)` | `kumosql transforms` | `kumosql/transforms/v1`: per-column transform classes and the reshape-only verdict |
| `serve(run_file, target, project=None, equivalence=False, synthetic=False, schema=None)` | `kumosql serve` | `kumosql/serve/v1`: whether a Malloy file's `run:` statements can serve a table |
| `containment(profiles, a, b, schema=None)` | `kumosql containment` | `kumosql/containment/v1`: whether every value of column A appears in column B |
| `scan_tableau(path)` | `kumosql assets tableau` | Table reads in local Tableau workbooks |
| `scan_notebook(path)` | `kumosql assets notebook` | Reads and writes in notebook SQL magic cells |
| `change_report(base, head, schema=None)` | `kumosql change-report` | Model changes between two Dataform folders |
| `mcp_tools()` | `kumosql mcp tools` | Supported offline tools and their input schemas |
| `mcp_call(project_dir, tool, arguments=None, schema=None)` | `kumosql mcp call` | A bounded answer from one local tool. Pass arguments as a dictionary |
| `facts(project_dir, schema=None)` | `kumosql facts` | `kumosql/facts/v1` with Dataform assertion facts and a manifest |
| `prove(left, right, *, same_tie_breaking=False, contracts=None, schema=None)` | `kumosql prove` | `kumosql/prove/v1` with equivalence status and assumptions for two inline queries |
| `checks(contracts, schema=None)` | `kumosql checks` | `kumosql/checks/v1` with violation SQL and Dataform assertions for review |
| `json_schema(command)` | `kumosql schema` | The JSON Schema (draft 2020-12) of a command's document |

`kumosql.lineage(compiled_graph="graph.json", jobs="history.json")` reads a compiled Dataform graph and a local job export. You can also pass a trusted job manifest or folder, which reads the scripts the manifest names. The report can contain SQL expressions and filter values.

`schema` is a table schema file, as for the command's `--schema` flag. `kumosql.COMMANDS` lists the names accepted by `json_schema`. `kumosql.__version__` is the KumoSQL version, the same as each analysis report's `kumosql_version`.

The [CLI guide](https://github.com/wojoe-444/KumoSQL-Rust/blob/main/docs/cli.md) describes each document's fields, the determinism guarantees and schema versioning. They apply unchanged.

## Errors

Where the command exits with status 2 or 1 and prints a `kumosql/error/v1` document, the function raises `kumosql.KumoSQLError`, a subclass of `ValueError`. Its `kind` is the document's `error.kind` (`not_found`, `not_readable`, `bad_schema_file`, `bad_input`, `bad_arguments` or `internal`), and its message is `error.message`. Messages name files by their last path part only and never include file contents or SQL. A failure inside an analysis raises `KumoSQLError` with kind `internal`; it never crashes the interpreter. Passing an argument of the wrong type, such as a number for a path, raises `TypeError`.

Anything that could not be read is listed in the document's `unknown` (or `unread`) array, as with the command, and is not an error.

## Threads

Each call releases the GIL while the analysis runs, so other Python threads keep running and several analyses can run at once from a thread pool.
