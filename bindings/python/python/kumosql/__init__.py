"""Offline JSON reports on SQL, SQLX, Dataform projects, Malloy models, Malloy serving and
saved data profiles.

Each function runs the same code as the matching ``kumosql`` command and returns its JSON
document as a ``dict``: the same keys, in the same order, with the same values, starting with
``schema`` (``kumosql/<command>/v1``) and ``kumosql_version``. ``json_schema(command)`` returns
the JSON Schema of each document.

Everything runs locally with no network connection, telemetry or writes. Job manifests also
read the scripts they name. An input that cannot be used raises :class:`KumoSQLError`.
"""

from __future__ import annotations

import json
import os
from collections.abc import Mapping, Sequence
from typing import Any, Union

from . import _native

__all__ = [
    "COMMANDS",
    "KumoSQLError",
    "__version__",
    "BUSINESS_CHECKS_REQUEST",
    "business_checks",
    "CUBE_PLAN_REQUEST",
    "cube_plan",
    "check",
    "change_report",
    "mcp_call",
    "mcp_tools",
    "scan_notebook",
    "scan_tableau",
    "checks",
    "containment",
    "containment_json",
    "containment_values",
    "facts",
    "fix_sql",
    "format_sql",
    "json_schema",
    "lineage",
    "load_actions",
    "prove",
    "query_containment",
    "read_malloy",
    "read_malloy_text",
    "resolve_fields",
    "resolve_fields_text",
    "request_json",
    "rewrite",
    "semantic_parity",
    "serve",
    "to_sqlx",
    "serve_text",
    "transforms",
    "untangle",
]

__version__: str = _native.VERSION
"""The KumoSQL version; every document's ``kumosql_version``."""

COMMANDS: tuple[str, ...] = tuple(_native.command_names())
"""The command names :func:`json_schema` takes."""

StrPath = Union[str, "os.PathLike[str]"]
Schema = Union[StrPath, dict[str, Any], list[dict[str, Any]]]


class KumoSQLError(ValueError):
    """An input could not be used, or (kind ``internal``) the analysis failed.

    ``kind`` is the ``error.kind`` of the command's ``kumosql/error/v1`` document:
    ``not_found``, ``not_readable``, ``bad_schema_file``, ``bad_input``, ``bad_arguments`` or
    ``internal``. ``message`` is its ``error.message``. Messages name files by their last path
    part only and never include file contents or SQL.
    """

    def __init__(self, kind: str, message: str) -> None:
        super().__init__(message)
        self.kind = kind
        self.message = message

    def __reduce__(self) -> tuple[Any, tuple[str, str]]:
        return (type(self), (self.kind, self.message))

    def __repr__(self) -> str:
        return f"KumoSQLError(kind={self.kind!r}, message={self.message!r})"


def _document(result: tuple[int, str]) -> dict[str, Any]:
    # The native call returns the binary's exit status and its exact stdout. Parsing that text
    # keeps the document's key order and values exactly as the binary prints them.
    status, text = result
    document: dict[str, Any] = json.loads(text)
    if status != 0:
        error = document["error"]
        raise KumoSQLError(error["kind"], error["message"])
    return document


def _schema_args(
    schema: Schema | None, schema_text: str | None
) -> tuple[StrPath | None, str | None]:
    if schema is not None and schema_text is not None:
        raise KumoSQLError("bad_arguments", "give either schema or schema_text")
    if isinstance(schema, (dict, list)):
        return None, _json_text(schema, _native.MAX_SCHEMA_BYTES, "bad_schema_file")
    return schema, schema_text


def load_actions(
    dir: StrPath, schema: Schema | None = None, *, schema_text: str | None = None
) -> dict[str, Any]:
    """One record per Dataform action of the project folder ``dir`` (``kumosql actions``).

    An optional schema is validated but does not change the records.
    Returns a ``kumosql/actions/v1`` document.
    """
    return _document(_native.actions(dir, *_schema_args(schema, schema_text)))


def read_malloy(
    dir: StrPath, schema: Schema | None = None, *, schema_text: str | None = None
) -> dict[str, Any]:
    """One record per Malloy source in the models folder ``dir``, imports followed across files
    (``kumosql malloy``).

    ``schema`` is validated but does not change the records. Returns a ``kumosql/malloy/v1``
    document.
    """
    return _document(_native.malloy(dir, *_schema_args(schema, schema_text)))


def resolve_fields(
    dir: StrPath,
    source: str,
    paths: Sequence[str],
    schema: Schema | None = None,
    *,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Resolve each field path from ``source`` through its joins and, with ``schema``, into the
    records of its table (``kumosql malloy resolve``).

    ``paths`` is a list of paths such as ``"regions.region_label"``; at least one is required.
    Returns a ``kumosql/malloy-resolve/v1`` document.
    """
    if isinstance(paths, str):
        raise TypeError("paths must be a list of strings, not a single string")
    return _document(_native.malloy_resolve(dir, source, list(paths), *_schema_args(schema, schema_text)))


def _buffers(
    name: str, text: str, buffers: Mapping[str, str] | None
) -> tuple[str, str, list[tuple[str, str]]]:
    return name, text, list(buffers.items()) if buffers is not None else []


def read_malloy_text(
    text: str,
    *,
    name: str = "main.malloy",
    buffers: Mapping[str, str] | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Read sources from the main Malloy text and any additional named buffers.

    Give relative .malloy names using / separators. Imports only see these documents.
    """
    return _document(
        _native.malloy_text(_buffers(name, text, buffers), *_schema_args(schema, schema_text))
    )


def resolve_fields_text(
    text: str,
    source: str,
    paths: Sequence[str],
    *,
    name: str = "main.malloy",
    buffers: Mapping[str, str] | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Resolve fields in the same in-memory documents as read_malloy_text."""
    if isinstance(paths, str):
        raise TypeError("paths must be a list of strings, not a single string")
    return _document(
        _native.malloy_resolve_text(
            _buffers(name, text, buffers), source, list(paths), *_schema_args(schema, schema_text)
        )
    )


def serve_text(
    text: str,
    target: str,
    *,
    name: str = "main.malloy",
    buffers: Mapping[str, str] | None = None,
    target_sql: str | None = None,
    equivalence: bool = False,
    synthetic: bool = False,
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Check runs in text, following only imports from the supplied buffers.

    target may be a logical name for target_sql. Proof and synthetic checks are opt-in.
    """
    return _document(
        _native.serve_text(
            _buffers(name, text, buffers), target, target_sql, bool(equivalence), bool(synthetic),
            *_schema_args(schema, schema_text),
        )
    )


def transforms(
    dir: StrPath,
    table: str | None = None,
    schema: Schema | None = None,
    *,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Per-column transform classes and the reshape-only verdict of each table built in the
    Dataform project folder ``dir`` (``kumosql transforms``).

    ``table`` limits the report to one table (its key, its name, or a unique trailing part).
    With ``schema``, declared tables' columns come from it. Returns a ``kumosql/transforms/v1``
    document.
    """
    return _document(_native.transforms(dir, table, *_schema_args(schema, schema_text)))


def serve(
    run_file: StrPath,
    target: str,
    project: StrPath | None = None,
    equivalence: bool = False,
    synthetic: bool = False,
    schema: Schema | None = None,
    *,
    schema_text: str | None = None,
    target_sql: str | None = None,
) -> dict[str, Any]:
    """Whether the ``run:`` statements of the Malloy file ``run_file`` can serve the table
    ``target`` (``kumosql serve``).

    Give either a Dataform ``project`` or direct ``target_sql``, or omit both. With ``schema``,
    column types come from it. ``equivalence`` attempts a static proof and ``synthetic`` compares
    results on seeded synthetic data; both run locally. Returns a ``kumosql/serve/v1`` document.
    """
    return _document(
        _native.serve(
            run_file, target, project, bool(equivalence), bool(synthetic),
            *_schema_args(schema, schema_text), target_sql,
        )
    )


def _json_text(data: Any, limit: int, kind: str) -> str:
    # Bound the serialized copy too, including repeated references to the same object.
    encoder = json.JSONEncoder(allow_nan=False, ensure_ascii=False, separators=(",", ":"))
    buf = bytearray()
    try:
        for chunk in encoder.iterencode(data):
            remaining = limit - len(buf)
            part = chunk.encode("utf-8")
            if len(part) > remaining:
                raise KumoSQLError(kind, f"JSON exceeds the {limit}-byte limit")
            buf.extend(part)
    except KumoSQLError:
        raise
    except (TypeError, ValueError, RecursionError, OverflowError):
        raise KumoSQLError(kind, "expected JSON-compatible data") from None
    return buf.decode("utf-8")


def containment(
    profiles: StrPath | dict[str, Any] | list[dict[str, Any]],
    a: str,
    b: str,
    schema: Schema | None = None,
    *,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Whether every value of column ``a`` appears in column ``b`` (both ``TABLE.COLUMN``), from
    a file, folder, v1 profile dict, list of profiles or dict containing a profiles list.

    ``schema`` is validated but does not change the answer. Returns a
    ``kumosql/containment/v1`` document.
    """
    args = _schema_args(schema, schema_text)
    if isinstance(profiles, (dict, list)):
        text = _json_text(profiles, _native.MAX_CONTAINMENT_BYTES, "bad_input")
        return _document(_native.containment_json(text, a, b, *args))
    return _document(_native.containment(profiles, a, b, *args))


def containment_json(
    profiles: str,
    a: str,
    b: str,
    schema: Schema | None = None,
    *,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Compare two TABLE.COLUMN selectors in v1 profile JSON text (up to 8 MiB)."""
    return _document(_native.containment_json(profiles, a, b, *_schema_args(schema, schema_text)))


def containment_values(
    a_values: list[Any] | tuple[Any, ...] | set[Any] | frozenset[Any],
    b_values: list[Any] | tuple[Any, ...] | set[Any] | frozenset[Any],
    *,
    a_complete: bool = False,
    b_complete: bool = False,
    a_nulls: int = 0,
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Compare two collections of JSON values (``kumosql containment --values``).

    Each collection contains observations unless explicitly marked complete.
    ``a_nulls`` adds to the number of None entries in A. The result uses labels
    ``a`` and ``b`` and can include missing values from A.
    """
    data = {
        "a_values": list(a_values) if isinstance(a_values, (set, frozenset)) else a_values,
        "b_values": list(b_values) if isinstance(b_values, (set, frozenset)) else b_values,
        "a_complete": a_complete,
        "b_complete": b_complete,
        "a_nulls": a_nulls,
    }
    args = _schema_args(schema, schema_text)
    text = _json_text(data, _native.MAX_CONTAINMENT_BYTES, "bad_input")
    return _document(_native.containment_values(text, *args))


def fix_sql(
    sql: str,
    rules: Sequence[str] = (),
    *,
    schema: Schema | None = None,
    schema_text: str | None = None,
    unique_keys: dict[str, list[list[str]]] | None = None,
) -> dict[str, Any]:
    """Fix SQLFluff codes in SQL or SQLX. Return sql, changed and applied codes.

    Empty rules selects RF02, ST09, AM04, AM06, ST03, ST11, AM05 and ST05.
    Supply complete ordered schemas and only guaranteed unique keys, e.g.
    unique_keys={"customers": [["id"]]}. Unresolved edits are skipped.
    """
    if isinstance(rules, str):
        raise TypeError("pass SQLFluff codes as a sequence of strings")
    return _document(
        _native.fix_sql(sql, list(rules), unique_keys or {}, *_schema_args(schema, schema_text))
    )


def format_sql(sql: str) -> dict[str, Any]:
    """Format inline SQL or SQLX. The formatted text is in ``sql``."""
    return _document(_native.format_sql(sql))


def rewrite(sql: str, rules: Sequence[str] = ()) -> dict[str, Any]:
    """Apply verified rewrites in order. An empty sequence uses the canonical pipeline."""
    if isinstance(rules, str):
        raise TypeError("pass rule names as a sequence of strings")
    return _document(_native.rewrite(sql, list(rules)))


def facts(
    project_dir: StrPath, schema: Schema | None = None, *, schema_text: str | None = None
) -> dict[str, Any]:
    """Extract local Dataform assertion facts, refusals and a reusable contract manifest."""
    return _document(_native.facts(project_dir, *_schema_args(schema, schema_text)))


def checks(
    contracts: StrPath, schema: Schema | None = None, *, schema_text: str | None = None
) -> dict[str, Any]:
    """Render violation SQL and Dataform assertions from a JSON or YAML manifest or saved facts report."""
    return _document(_native.checks(contracts, *_schema_args(schema, schema_text)))


BUSINESS_CHECKS_REQUEST: str = _native.BUSINESS_CHECKS_REQUEST
"""The ``request`` value of a :func:`business_checks` request."""


def business_checks(request: StrPath | Mapping[str, Any]) -> dict[str, Any]:
    """Generate join match, disjoint key, period overlap and invoice reconciliation checks.

    ``request`` is a ``kumosql/business-checks-request/v1`` mapping, or the path of a JSON file
    holding one. Returns a ``kumosql/business-checks/v1`` document with one zero-row BigQuery
    query per check, in request order. Nothing is run: ``executed`` is always ``False``.
    """
    if isinstance(request, Mapping):
        text = _json_text(request, _native.MAX_BUSINESS_CHECKS_BYTES, "bad_input")
        return _document(_native.business_checks_json(text))
    if not isinstance(request, (str, os.PathLike)):
        raise TypeError("pass a request mapping or the path of a request file")
    return _document(_native.business_checks(request))


CUBE_PLAN_REQUEST: str = _native.CUBE_PLAN_REQUEST
"""The ``request`` value of a :func:`cube_plan` request."""


def cube_plan(
    request: StrPath | Mapping[str, Any],
    *,
    contracts: StrPath | None = None,
    policy: str | None = None,
) -> dict[str, Any]:
    """Plan shared intermediate cubes for aggregate outputs over fact and dimension tables.

    ``request`` is a ``kumosql/cube-plan-request/v1`` mapping, or the path of a JSON file holding
    one. Optional ``contracts`` is the path of a JSON or YAML ``kumosql/contracts/v1`` manifest
    (or saved facts report) supplying ``column_agreement`` join shortcuts. Optional ``policy``
    selects ``strict``, ``analysis``, ``contractual`` (default), or ``exploratory`` (which never
    applies shortcuts). Returns a ``kumosql/cube-plan/v1`` document: the intermediates to
    materialize, the source and SQL sketch of every output, planned and naive costs, and refused
    roll-ups with reasons. Nothing is run: ``executed`` is always ``False``.
    """
    if policy is not None and not isinstance(policy, str):
        raise TypeError("policy must be a string or None")
    if isinstance(request, Mapping):
        text = _json_text(request, _native.MAX_CUBE_PLAN_BYTES, "bad_input")
        return _document(_native.cube_plan_json(text, contracts, policy))
    if not isinstance(request, (str, os.PathLike)):
        raise TypeError("pass a request mapping or the path of a request file")
    return _document(_native.cube_plan(request, contracts, policy))


def prove(
    left: str,
    right: str,
    *,
    same_tie_breaking: bool = False,
    contracts: StrPath | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Prove query equivalence under optional assumptions from a JSON or YAML manifest or facts report.

    Opt in to same_tie_breaking only if ties break identically on both sides.
    Read status together with assumptions, contract_assumptions and excluded_contracts.
    """
    return _document(
        _native.prove(
            left, right, same_tie_breaking, contracts, *_schema_args(schema, schema_text)
        )
    )


def check(sql: str) -> dict[str, Any]:
    """Run offline static checks and report tie-dependent sites in one query."""
    return _document(_native.check(sql))


def lineage(
    sql: str | None = None,
    *,
    compiled_graph: StrPath | None = None,
    jobs: StrPath | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Trace output columns of an inline query or a local compiled Dataform graph.

    Pass either ``sql`` or ``compiled_graph``. Graph mode accepts an optional job history,
    manifest or job folder and a source table schema. Manifests read the scripts they name.
    The ``kumosql/lineage/v1`` graph report can contain SQL expressions and filter values.
    """
    if compiled_graph is not None:
        if sql is not None:
            raise KumoSQLError("bad_arguments", "pass only one of sql and compiled_graph")
        return _document(
            _native.compiled_lineage(compiled_graph, jobs, *_schema_args(schema, schema_text))
        )
    if jobs is not None or schema is not None or schema_text is not None:
        raise KumoSQLError("bad_arguments", "jobs and schema require compiled_graph")
    if sql is None:
        raise KumoSQLError("bad_arguments", "pass sql or compiled_graph")
    return _document(_native.lineage(sql))


def query_containment(
    narrow: str, broad: str, *, set: bool = False, same_tie_breaking: bool = False
) -> dict[str, Any]:
    """Check query containment, including multiplicities unless ``set=True``.

    Opt into ``same_tie_breaking`` only if ties break identically on both sides.
    """
    return _document(_native.query_containment(narrow, broad, set, same_tie_breaking))


def to_sqlx(path: StrPath | None = None, *, sql: str | None = None) -> dict[str, Any]:
    """Convert SQL (a workbook, a job's script, DDL and DML) to Dataform SQLX files
    (``kumosql to-sqlx``).

    Give exactly one of ``path``, a SQL file read as UTF-8, and ``sql``, SQL text. Returns a
    ``kumosql/to-sqlx/v1`` document: ``files`` (each ``{"path": "definitions/....sqlx",
    "contents": ...}``) and ``warnings``. Nothing is written to disk.
    """
    if (path is None) == (sql is None):
        raise TypeError("give exactly one of path and sql")
    if sql is not None and not isinstance(sql, str):
        raise TypeError("sql must be a string")
    return _document(_native.to_sqlx(path, sql))


def json_schema(command: str) -> dict[str, Any]:
    """The JSON Schema (draft 2020-12) of a command's document (``kumosql schema``).

    ``command`` is one of :data:`COMMANDS`.
    """
    return _document(_native.json_schema(command))


def scan_tableau(path: StrPath) -> dict[str, Any]:
    """List table reads from a local Tableau workbook (.twb or .twbx) or folder."""
    return _document(_native.scan_tableau(path))


def scan_notebook(path: StrPath) -> dict[str, Any]:
    """List table reads and writes in SQL magic cells of a notebook or folder."""
    return _document(_native.scan_notebook(path))


def change_report(
    base: StrPath,
    head: StrPath,
    schema: Schema | None = None,
    *,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Compare two local Dataform folders, optionally using the same schema for both."""
    return _document(_native.change_report(base, head, *_schema_args(schema, schema_text)))


def untangle(
    project_dir: StrPath,
    *,
    compare: StrPath | None = None,
    usage: StrPath | None = None,
    generated_tags: Sequence[str] = (),
    generated_paths: Sequence[str] = (),
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Score pipeline complexity, duplication, pure reshape wrappers and DAG tangle
    (``kumosql untangle``).

    Returns a ``kumosql/untangle/v1`` document.
    """
    if isinstance(generated_tags, str):
        raise TypeError("generated_tags must be a sequence of strings, not a single string")
    if isinstance(generated_paths, str):
        raise TypeError("generated_paths must be a sequence of strings, not a single string")
    return _document(
        _native.untangle(
            project_dir,
            compare,
            usage,
            list(generated_tags) if generated_tags else None,
            list(generated_paths) if generated_paths else None,
            *_schema_args(schema, schema_text),
        )
    )


def mcp_tools() -> dict[str, Any]:
    """List supported offline MCP tools with their input schemas."""
    return _document(_native.mcp_tools())


def mcp_call(
    project_dir: StrPath,
    tool: str,
    arguments: dict[str, Any] | None = None,
    schema: Schema | None = None,
    *,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Run one supported MCP tool locally on a Dataform project, without a server."""
    payload = json.dumps({} if arguments is None else arguments, allow_nan=False)
    return _document(
        _native.mcp_call(project_dir, tool, payload, *_schema_args(schema, schema_text))
    )


def request_json(request: str) -> dict[str, Any]:
    """Return a versioned inline response, including protocol errors as data."""
    if not isinstance(request, str):
        raise TypeError("request must be JSON text")
    # Even ASCII requires one byte per character. Avoid a large allocation in PyO3.
    if len(request) > _native.MAX_REQUEST_BYTES:
        return {"version": 1, "status": "error", "code": "too_large"}
    try:
        response = _native.request_json(request)
    except UnicodeEncodeError:
        # Lone surrogates are not UTF-8. Report them as the C and web hosts do, after the size cap.
        size = len(request.encode("utf-8", "surrogatepass"))
        code = "too_large" if size > _native.MAX_REQUEST_BYTES else "invalid_request"
        return {"version": 1, "status": "error", "code": code}
    return json.loads(response)


def semantic_parity(
    legacy_sql: str,
    replacement_sql: str | None = None,
    *,
    columns: Sequence[str] | None = None,
    star: StrPath | None = None,
    workbook: StrPath | None = None,
    contracts: StrPath | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
    same_tie_breaking: bool = False,
) -> dict[str, Any]:
    """Check semantic information parity between ``legacy_sql`` and a replacement SQL query
    or ``star`` specification file (``kumosql semantic-parity``).

    Returns a ``kumosql/semantic-parity/v1`` document.
    """
    if isinstance(columns, str):
        raise TypeError("columns must be a list of strings, not a single string")
    col_list = list(columns) if columns is not None else None
    schema_path, schema_body = _schema_args(schema, schema_text)
    return _document(
        _native.semantic_parity(
            legacy_sql,
            replacement_sql,
            col_list,
            star,
            workbook,
            contracts,
            schema_path,
            schema_body,
            same_tie_breaking,
        )
    )
