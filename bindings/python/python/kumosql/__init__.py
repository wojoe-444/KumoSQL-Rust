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
    "check",
    "change_report",
    "mcp_call",
    "mcp_tools",
    "scan_notebook",
    "scan_tableau",
    "checks",
    "containment",
    "facts",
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
    "rewrite",
    "serve",
    "serve_text",
    "transforms",
]

__version__: str = _native.VERSION
"""The KumoSQL version; every document's ``kumosql_version``."""

COMMANDS: tuple[str, ...] = tuple(_native.command_names())
"""The command names :func:`json_schema` takes."""

StrPath = Union[str, "os.PathLike[str]"]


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


def load_actions(dir: StrPath, schema: StrPath | None = None) -> dict[str, Any]:
    """One record per Dataform action of the project folder ``dir`` (``kumosql actions``).

    ``schema`` is a table schema file; it is validated but does not change the records.
    Returns a ``kumosql/actions/v1`` document.
    """
    return _document(_native.actions(dir, schema))


def read_malloy(dir: StrPath, schema: StrPath | None = None) -> dict[str, Any]:
    """One record per Malloy source in the models folder ``dir``, imports followed across files
    (``kumosql malloy``).

    ``schema`` is validated but does not change the records. Returns a ``kumosql/malloy/v1``
    document.
    """
    return _document(_native.malloy(dir, schema))


def resolve_fields(
    dir: StrPath,
    source: str,
    paths: Sequence[str],
    schema: StrPath | None = None,
) -> dict[str, Any]:
    """Resolve each field path from ``source`` through its joins and, with ``schema``, into the
    records of its table (``kumosql malloy resolve``).

    ``paths`` is a list of paths such as ``"regions.region_label"``; at least one is required.
    Returns a ``kumosql/malloy-resolve/v1`` document.
    """
    if isinstance(paths, str):
        raise TypeError("paths must be a list of strings, not a single string")
    return _document(_native.malloy_resolve(dir, source, list(paths), schema))


def _buffers(
    name: str, text: str, buffers: Mapping[str, str] | None
) -> tuple[str, str, list[tuple[str, str]]]:
    return name, text, list(buffers.items()) if buffers is not None else []


def read_malloy_text(
    text: str,
    *,
    name: str = "main.malloy",
    buffers: Mapping[str, str] | None = None,
    schema: StrPath | None = None,
) -> dict[str, Any]:
    """Read sources from the main Malloy text and any additional named buffers.

    Give relative .malloy names using / separators. Imports only see these documents.
    """
    return _document(_native.malloy_text(_buffers(name, text, buffers), schema))


def resolve_fields_text(
    text: str,
    source: str,
    paths: Sequence[str],
    *,
    name: str = "main.malloy",
    buffers: Mapping[str, str] | None = None,
    schema: StrPath | None = None,
) -> dict[str, Any]:
    """Resolve fields in the same in-memory documents as read_malloy_text."""
    if isinstance(paths, str):
        raise TypeError("paths must be a list of strings, not a single string")
    return _document(
        _native.malloy_resolve_text(_buffers(name, text, buffers), source, list(paths), schema)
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
    schema: StrPath | None = None,
) -> dict[str, Any]:
    """Check runs in text, following only imports from the supplied buffers.

    target may be a logical name for target_sql. Proof and synthetic checks are opt-in.
    """
    return _document(
        _native.serve_text(
            _buffers(name, text, buffers), target, target_sql, bool(equivalence), bool(synthetic), schema
        )
    )


def transforms(
    dir: StrPath,
    table: str | None = None,
    schema: StrPath | None = None,
) -> dict[str, Any]:
    """Per-column transform classes and the reshape-only verdict of each table built in the
    Dataform project folder ``dir`` (``kumosql transforms``).

    ``table`` limits the report to one table (its key, its name, or a unique trailing part).
    With ``schema``, declared tables' columns come from it. Returns a ``kumosql/transforms/v1``
    document.
    """
    return _document(_native.transforms(dir, table, schema))


def serve(
    run_file: StrPath,
    target: str,
    project: StrPath | None = None,
    equivalence: bool = False,
    synthetic: bool = False,
    schema: StrPath | None = None,
    *,
    target_sql: str | None = None,
) -> dict[str, Any]:
    """Whether the ``run:`` statements of the Malloy file ``run_file`` can serve the table
    ``target`` (``kumosql serve``).

    Give either a Dataform ``project`` or direct ``target_sql``, or omit both. With ``schema``,
    column types come from it. ``equivalence`` attempts a static proof and ``synthetic`` compares
    results on seeded synthetic data; both run locally. Returns a ``kumosql/serve/v1`` document.
    """
    return _document(
        _native.serve(run_file, target, project, bool(equivalence), bool(synthetic), schema, target_sql)
    )


def containment(
    profiles: StrPath,
    a: str,
    b: str,
    schema: StrPath | None = None,
) -> dict[str, Any]:
    """Whether every value of column ``a`` appears in column ``b`` (both ``TABLE.COLUMN``), from
    saved data profiles: one JSON file or a folder of them (``kumosql containment``).

    ``schema`` is validated but does not change the answer. Returns a
    ``kumosql/containment/v1`` document.
    """
    return _document(_native.containment(profiles, a, b, schema))


def format_sql(sql: str) -> dict[str, Any]:
    """Format inline SQL or SQLX. The formatted text is in ``sql``."""
    return _document(_native.format_sql(sql))


def rewrite(sql: str, rules: Sequence[str] = ()) -> dict[str, Any]:
    """Apply verified rewrites in order. An empty sequence uses the canonical pipeline."""
    if isinstance(rules, str):
        raise TypeError("pass rule names as a sequence of strings")
    return _document(_native.rewrite(sql, list(rules)))


def facts(project_dir: StrPath, schema: StrPath | None = None) -> dict[str, Any]:
    """Extract local Dataform assertion facts, refusals and a reusable contract manifest."""
    return _document(_native.facts(project_dir, schema))


def checks(contracts: StrPath, schema: StrPath | None = None) -> dict[str, Any]:
    """Render violation SQL and Dataform assertions from a manifest or saved facts report."""
    return _document(_native.checks(contracts, schema))


def prove(
    left: str,
    right: str,
    *,
    same_tie_breaking: bool = False,
    contracts: StrPath | None = None,
    schema: StrPath | None = None,
) -> dict[str, Any]:
    """Prove query equivalence under optional assumptions from a manifest or facts report.

    Opt in to same_tie_breaking only if ties break identically on both sides.
    Read status together with assumptions, contract_assumptions and excluded_contracts.
    """
    return _document(_native.prove(left, right, same_tie_breaking, contracts, schema))


def check(sql: str) -> dict[str, Any]:
    """Run offline static checks and report tie-dependent sites in one query."""
    return _document(_native.check(sql))


def lineage(
    sql: str | None = None,
    *,
    compiled_graph: StrPath | None = None,
    jobs: StrPath | None = None,
    schema: StrPath | None = None,
) -> dict[str, Any]:
    """Trace output columns of an inline query or a local compiled Dataform graph.

    Pass either ``sql`` or ``compiled_graph``. Graph mode accepts an optional job history,
    manifest or job folder and a source table schema. Manifests read the scripts they name.
    The ``kumosql/lineage/v1`` graph report can contain SQL expressions and filter values.
    """
    if compiled_graph is not None:
        if sql is not None:
            raise KumoSQLError("bad_arguments", "pass only one of sql and compiled_graph")
        return _document(_native.compiled_lineage(compiled_graph, jobs, schema))
    if jobs is not None or schema is not None:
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


def change_report(base: StrPath, head: StrPath, schema: StrPath | None = None) -> dict[str, Any]:
    """Compare two local Dataform folders, optionally using the same schema for both."""
    return _document(_native.change_report(base, head, schema))


def mcp_tools() -> dict[str, Any]:
    """List supported offline MCP tools with their input schemas."""
    return _document(_native.mcp_tools())


def mcp_call(
    project_dir: StrPath,
    tool: str,
    arguments: dict[str, Any] | None = None,
    schema: StrPath | None = None,
) -> dict[str, Any]:
    """Run one supported MCP tool locally on a Dataform project, without a server."""
    payload = json.dumps({} if arguments is None else arguments, allow_nan=False)
    return _document(_native.mcp_call(project_dir, tool, payload, schema))
