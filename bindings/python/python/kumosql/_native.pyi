# Stubs for the native extension module. Command functions return the `kumosql` binary's exit status
# and its exact stdout (one compact JSON document); use the typed wrappers in `kumosql` instead.

import os

from typing_extensions import TypeAlias

_Path: TypeAlias = str | os.PathLike[str]
_Document: TypeAlias = tuple[str, str, list[tuple[str, str]]]

VERSION: str
MAX_CONTAINMENT_BYTES: int
MAX_BUSINESS_CHECKS_BYTES: int
BUSINESS_CHECKS_REQUEST: str
MAX_CUBE_PLAN_BYTES: int
CUBE_PLAN_REQUEST: str
MAX_SCHEMA_BYTES: int
MAX_PARITY_JSON_BYTES: int
MAX_REQUEST_BYTES: int

def request_json(request: str) -> str: ...
def scan_tableau(path: _Path) -> tuple[int, str]: ...
def scan_notebook(path: _Path) -> tuple[int, str]: ...
def change_report(
    base: _Path, head: _Path, schema: _Path | None = None, schema_text: str | None = None
) -> tuple[int, str]: ...
def mcp_tools() -> tuple[int, str]: ...
def mcp_call(
    project_dir: _Path,
    tool: str,
    arguments: str,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...

def actions(
    project_dir: _Path, schema: _Path | None = None, schema_text: str | None = None
) -> tuple[int, str]: ...
def compiled_lineage(
    compiled_graph: _Path,
    jobs: _Path | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def malloy(
    models_dir: _Path, schema: _Path | None = None, schema_text: str | None = None
) -> tuple[int, str]: ...
def malloy_text(
    document: _Document, schema: _Path | None, schema_text: str | None
) -> tuple[int, str]: ...
def malloy_resolve_text(
    document: _Document,
    source: str,
    paths: list[str],
    schema: _Path | None,
    schema_text: str | None,
) -> tuple[int, str]: ...
def serve_text(
    document: _Document,
    target: str,
    target_sql: str | None,
    equivalence: bool,
    synthetic: bool,
    schema: _Path | None,
    schema_text: str | None,
) -> tuple[int, str]: ...
def malloy_resolve(
    models_dir: _Path, source: str, paths: list[str], schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def transforms(
    project_dir: _Path, table: str | None = None, schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def untangle(
    project_dir: _Path,
    compare: _Path | None = None,
    usage: _Path | None = None,
    generated_tags: list[str] | None = None,
    generated_paths: list[str] | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def serve(
    run_file: _Path,
    target: str,
    project: _Path | None = None,
    equivalence: bool = False,
    synthetic: bool = False,
    schema: _Path | None = None,
    schema_text: str | None = None,
    target_sql: str | None = None,
) -> tuple[int, str]: ...
def containment(
    profiles: _Path, a: str, b: str, schema: _Path | None = None, schema_text: str | None = None
) -> tuple[int, str]: ...
def containment_json(
    profiles: str, a: str, b: str, schema: _Path | None = None, schema_text: str | None = None
) -> tuple[int, str]: ...
def containment_values(
    json: str, schema: _Path | None = None, schema_text: str | None = None
) -> tuple[int, str]: ...
def fix_sql(sql: str, rules: list[str], unique_keys: dict[str, list[list[str]]],
            schema: _Path | None = ..., schema_text: str | None = ...) -> tuple[int, str]: ...
def format_sql(sql: str) -> tuple[int, str]: ...
def rewrite(sql: str, rules: list[str]) -> tuple[int, str]: ...
def facts(
    project_dir: _Path, schema: _Path | None = None, schema_text: str | None = None
) -> tuple[int, str]: ...
def checks(
    contracts: _Path, schema: _Path | None = None, schema_text: str | None = None
) -> tuple[int, str]: ...
def business_checks(request: _Path) -> tuple[int, str]: ...
def business_checks_json(json: str) -> tuple[int, str]: ...
def cube_plan(
    request: _Path, contracts: _Path | None = None, policy: str | None = None
) -> tuple[int, str]: ...
def cube_plan_json(
    json: str, contracts: _Path | None = None, policy: str | None = None
) -> tuple[int, str]: ...
def prove(
    left: str,
    right: str,
    same_tie_breaking: bool,
    contracts: _Path | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def semantic_parity(
    legacy_sql: str,
    replacement_sql: str | None = None,
    columns: list[str] | None = None,
    star: _Path | None = None,
    workbook: _Path | None = None,
    contracts: _Path | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
    same_tie_breaking: bool = False,
) -> tuple[int, str]: ...
def check(sql: str) -> tuple[int, str]: ...
def lineage(sql: str) -> tuple[int, str]: ...
def query_containment(
    narrow: str, broad: str, set: bool, same_tie_breaking: bool
) -> tuple[int, str]: ...
def to_sqlx(path: _Path | None = None, sql: str | None = None) -> tuple[int, str]: ...
def sql_complexity(sql: str) -> tuple[int, str]: ...
def sql_validate(sql: str, max_chars: int | None = None) -> tuple[int, str]: ...
def sql_script(sql: str) -> tuple[int, str]: ...
def translate_duckdb(
    sql: str, bindings_path: _Path | None = None, bindings_json: str | None = None
) -> tuple[int, str]: ...
def eval_sql(
    sql: str,
    tables_path: _Path | None = None,
    tables_json: str | None = None,
    time_zone: str | None = None,
    now_micros: int | None = None,
) -> tuple[int, str]: ...
def facts_propagate(
    project_dir: _Path,
    contracts: _Path | None = None,
    policy: str = "contractual",
    now: int | None = None,
    max_age_seconds: int | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def contracts_admit(
    contracts: _Path,
    policy: str = "analysis",
    now: int | None = None,
    max_age_seconds: int | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def simplify_fd(
    sql: str,
    fds_path: _Path | None = None,
    fds_json: str | None = None,
    representative: str = "auto",
    distinct: bool = True,
    partition_by: bool = True,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def ties(
    sql: str,
    facts_path: _Path | None = None,
    facts_json: str | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def pipeline_graph(
    project_dir: _Path, schema: _Path | None = None, schema_text: str | None = None
) -> tuple[int, str]: ...
def impact(
    project_dir: _Path,
    table: str,
    column: str | None = None,
    kind: str | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def schema_change(project_dir: _Path, before: _Path, after: _Path) -> tuple[int, str]: ...
def project_checks(
    project_dir: _Path,
    check: str | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def column_docs(
    project_dir: _Path,
    table: str | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def coverage(
    project_dir: _Path,
    thresholds_path: _Path | None = None,
    thresholds_json: str | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def warehouse_lineage(
    jobs: list[_Path] = ...,
    project: _Path | None = None,
    columns: _Path | None = None,
    roots: list[str] = ...,
    targets: list[str] = ...,
    rows: str = "per_writer",
    window_start: str | None = None,
    window_end: str | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def json_schema(command: str) -> tuple[int, str]: ...
def command_names() -> list[str]: ...
