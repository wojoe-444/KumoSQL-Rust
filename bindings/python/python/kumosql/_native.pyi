# Stubs for the native extension module. Each function returns the `kumosql` binary's exit status
# and its exact stdout (one compact JSON document); use the typed wrappers in `kumosql` instead.

import os

from typing_extensions import TypeAlias

_Path: TypeAlias = str | os.PathLike[str]
_Document: TypeAlias = tuple[str, str, list[tuple[str, str]]]

VERSION: str

def actions(project_dir: _Path, schema: _Path | None = None) -> tuple[int, str]: ...
def malloy(models_dir: _Path, schema: _Path | None = None) -> tuple[int, str]: ...
def malloy_text(document: _Document, schema: _Path | None) -> tuple[int, str]: ...
def malloy_resolve_text(
    document: _Document, source: str, paths: list[str], schema: _Path | None
) -> tuple[int, str]: ...
def serve_text(
    document: _Document,
    target: str,
    target_sql: str | None,
    equivalence: bool,
    synthetic: bool,
    schema: _Path | None,
) -> tuple[int, str]: ...
def malloy_resolve(
    models_dir: _Path, source: str, paths: list[str], schema: _Path | None = None
) -> tuple[int, str]: ...
def transforms(
    project_dir: _Path, table: str | None = None, schema: _Path | None = None
) -> tuple[int, str]: ...
def serve(
    run_file: _Path,
    target: str,
    project: _Path | None = None,
    equivalence: bool = False,
    synthetic: bool = False,
    schema: _Path | None = None,
    target_sql: str | None = None,
) -> tuple[int, str]: ...
def containment(
    profiles: _Path, a: str, b: str, schema: _Path | None = None
) -> tuple[int, str]: ...
def json_schema(command: str) -> tuple[int, str]: ...
def command_names() -> list[str]: ...
