"""Offline, deterministic JSON reports on Dataform projects, Malloy models, Malloy serving and
saved data profiles.

Each function runs the same code as the matching ``kumosql`` command and returns its JSON
document as a ``dict``: the same keys, in the same order, with the same values, starting with
``schema`` (``kumosql/<command>/v1``) and ``kumosql_version``. ``json_schema(command)`` returns
the JSON Schema of each document.

Everything runs locally: no network connection, no telemetry, no files written. Only the paths
passed in are read. An input that cannot be used raises :class:`KumoSQLError`.
"""

from __future__ import annotations

import json
import os
from collections.abc import Sequence
from typing import Any, Union

from . import _native

__all__ = [
    "COMMANDS",
    "KumoSQLError",
    "__version__",
    "containment",
    "containment_json",
    "containment_values",
    "json_schema",
    "load_actions",
    "read_malloy",
    "resolve_fields",
    "serve",
    "transforms",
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
) -> dict[str, Any]:
    """Whether the ``run:`` statements of the Malloy file ``run_file`` can serve the table
    ``target`` (``kumosql serve``).

    With ``project``, the target is a model of that Dataform project folder. With ``schema``,
    column types come from it. ``equivalence`` attempts a static proof and ``synthetic`` compares
    results on seeded synthetic data; both run locally. Returns a ``kumosql/serve/v1`` document.
    """
    return _document(
        _native.serve(
            run_file, target, project, bool(equivalence), bool(synthetic),
            *_schema_args(schema, schema_text),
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


def json_schema(command: str) -> dict[str, Any]:
    """The JSON Schema (draft 2020-12) of a command's document (``kumosql schema``).

    ``command`` is one of :data:`COMMANDS`: ``actions``, ``malloy``, ``malloy-resolve``,
    ``transforms``, ``serve``, ``containment`` or ``error``.
    """
    return _document(_native.json_schema(command))
