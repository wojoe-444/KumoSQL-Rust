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
from typing import Any, Literal, Union, overload

from . import _native

__all__ = [
    "COMMANDS",
    "KumoSQLError",
    "__version__",
    "assertions",
    "BUSINESS_CHECKS_REQUEST",
    "business_checks",
    "CUBE_PLAN_REQUEST",
    "cube_plan",
    "cube_plan_outputs",
    "check",
    "catalog_import",
    "change_report",
    "mcp_call",
    "mcp_tools",
    "scan_notebook",
    "scan_tableau",
    "checks",
    "replay",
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
    "sql_complexity",
    "sql_script",
    "sql_validate",
    "simplify_fd",
    "ties",
    "translate_duckdb",
    "eval_sql",
    "facts_propagate",
    "contracts_admit",
    "pipeline_graph",
    "impact",
    "schema_change",
    "project_checks",
    "column_docs",
    "coverage",
    "warehouse_lineage",
    "table_profile",
    "duplicates",
    "overlap",
    "rollups",
    "model_reuse",
    "view_candidates",
    "reconcile_sql",
    "fingerprint_sql",
    "key_check_sql",
    "infer_schema",
    "join_order",
    "incremental",
    "ci_check",
    "consolidate",
    "shared_models",
    "minimize",
    "reduce",
    "advisor",
    "metric_definition",
    "metric_diff",
    "metric_candidates",
    "metric_proof",
    "metric_consistency",
    "metric_acknowledge",
    "duplicate_drift",
    "job_lineage_compare",
    "verify",
    "apply_plan",
    "plan_refactor",
    "suggest_tests",
    "shared_core",
    "report_map",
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


def _records(result: tuple[int, str]) -> list[dict[str, Any]]:
    # JSON lines: one record per line, as the binary prints them. A failure is one error document.
    status, text = result
    if status != 0:
        _document(result)
    return [json.loads(line) for line in text.splitlines() if line.strip()]


def _schema_args(
    schema: Schema | None, schema_text: str | None
) -> tuple[StrPath | None, str | None]:
    if schema is not None and schema_text is not None:
        raise KumoSQLError("bad_arguments", "give either schema or schema_text")
    if isinstance(schema, (dict, list)):
        return None, _json_text(schema, _native.MAX_SCHEMA_BYTES, "bad_schema_file")
    return schema, schema_text


def _max_sql_bytes(value: int | None) -> int | None:
    """The SQL size cap as the native layer takes it: a number outside 1..67108864 is refused by
    the library with a ``bad_arguments`` error, so a negative or oversized int only needs to fit."""
    if value is None:
        return None
    if isinstance(value, bool) or not isinstance(value, int):
        raise TypeError("max_sql_bytes must be an int or None")
    return min(max(value, 0), 2**64 - 1)


def _cost_args(
    stats: Sequence[StrPath] | None,
    dry_run_bytes: StrPath | None,
    slot_ms_per_gb: float | None,
    usd_per_tb: float | None,
    usd_per_slot_hour: float | None,
) -> tuple[Any, ...]:
    if isinstance(stats, (str, os.PathLike)):
        raise TypeError("stats must be a sequence of paths, not a single path")
    return (
        list(stats) if stats else None,
        dry_run_bytes,
        slot_ms_per_gb,
        usd_per_tb,
        usd_per_slot_hour,
    )


def load_actions(
    dir: StrPath,
    schema: Schema | None = None,
    *,
    schema_text: str | None = None,
    compiled: StrPath | None = None,
) -> dict[str, Any]:
    """One record per Dataform action of the project folder ``dir`` (``kumosql actions``).

    An optional schema is validated but does not change the records. ``compiled`` is the file
    written by ``dataform compile --json``: its SQL, targets, dependencies and declarations are
    the truth, and ``resolution`` says how many actions came from it versus raw files.
    Returns a ``kumosql/actions/v1`` document.
    """
    return _document(_native.actions(dir, *_schema_args(schema, schema_text), compiled))


def read_malloy(
    dir: StrPath | None = None,
    schema: Schema | None = None,
    *,
    schema_text: str | None = None,
    config: StrPath | None = None,
) -> dict[str, Any]:
    """One record per Malloy source in the models folder ``dir``, imports followed across files
    (``kumosql malloy``).

    ``config`` is the path of a ``kumosql.yaml`` file (no file is discovered): without ``dir``
    its ``semantic.models`` is read, and its ``malloy_ignore`` and ``semantic.ignore`` globs
    leave files out. ``schema`` is validated but does not change the records. Returns a
    ``kumosql/malloy/v1`` document.
    """
    return _document(_native.malloy(dir, *_schema_args(schema, schema_text), config))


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
    compiled: StrPath | None = None,
) -> dict[str, Any]:
    """Per-column transform classes and the reshape-only verdict of each table built in the
    Dataform project folder ``dir`` (``kumosql transforms``).

    ``table`` limits the report to one table (its key, its name, or a unique trailing part).
    With ``schema``, declared tables' columns come from it. Returns a ``kumosql/transforms/v1``
    document.
    """
    return _document(
        _native.transforms(dir, table, *_schema_args(schema, schema_text), compiled)
    )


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


def rewrite(
    sql: str,
    rules: Sequence[str] = (),
    *,
    schema: Schema | None = None,
    schema_text: str | None = None,
    facts: StrPath | Mapping[str, Any] | None = None,
    contracts: StrPath | None = None,
) -> dict[str, Any]:
    """Apply verified rewrites in order. An empty sequence uses the canonical pipeline.

    Each rule is verified against the last proven text. A rule whose output cannot be proven is
    skipped and listed in ``skipped_rules`` with its reason; the others continue, and ``sql`` is
    the composition of the proven steps (``applied_rules``).

    Pass ``schema`` (or ``schema_text``) for column names and types, ``facts`` (a mapping, or a
    JSON file, of ``{table: {unique_keys, not_null, functional_dependencies}}``) and
    ``contracts`` (a manifest or saved facts report), the inputs an ``unknown_reason`` asks for.
    Facts and contracts authorize the proofs that rest on them; ``assumptions`` lists the premises.
    """
    if isinstance(rules, str):
        raise TypeError("pass rule names as a sequence of strings")
    facts_path, facts_text = _json_arg(facts)
    return _document(
        _native.rewrite(
            sql,
            list(rules),
            *_schema_args(schema, schema_text),
            facts_path,
            facts_text,
            contracts,
        )
    )


def facts(
    project_dir: StrPath, schema: Schema | None = None, *, schema_text: str | None = None
) -> dict[str, Any]:
    """Extract local Dataform assertion facts, refusals and a reusable contract manifest."""
    return _document(_native.facts(project_dir, *_schema_args(schema, schema_text)))


def assertions(
    project_dir: StrPath,
    documented_keys: Sequence[StrPath] = (),
    contracts: StrPath | None = None,
    schema: Schema | None = None,
    *,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Report which declared assertions became facts (or why not), whether documented keys have
    assertions, and how generated checks compare with declared ones (``kumosql assertions``).

    ``documented_keys`` are Markdown (YAML front matter) or YAML files, or folders of them.
    ``contracts`` is an optional manifest or saved facts report whose facts are expected too.
    """
    if isinstance(documented_keys, (str, os.PathLike)):
        raise TypeError("pass documented_keys as a sequence of paths")
    return _document(
        _native.assertions(
            project_dir,
            [os.fspath(p) for p in documented_keys],
            contracts,
            *_schema_args(schema, schema_text),
        )
    )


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
    stats: Sequence[StrPath] | None = None,
    dry_run_bytes: StrPath | None = None,
    slot_ms_per_gb: float | None = None,
    usd_per_tb: float | None = None,
    usd_per_slot_hour: float | None = None,
) -> dict[str, Any]:
    """Plan shared intermediate cubes for aggregate outputs over fact and dimension tables.

    ``stats`` (statistics exports), ``dry_run_bytes`` and the three rates fill row and distinct
    counts the request leaves out and add ``cost_estimate``: bytes, slot time and money of the
    plan against the naive plan, each with its source or the input that is missing.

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
        return _document(
            _native.cube_plan_json(
                text,
                contracts,
                policy,
                *_cost_args(stats, dry_run_bytes, slot_ms_per_gb, usd_per_tb, usd_per_slot_hour),
            )
        )
    if not isinstance(request, (str, os.PathLike)):
        raise TypeError("pass a request mapping or the path of a request file")
    return _document(
        _native.cube_plan(
            request,
            contracts,
            policy,
            *_cost_args(stats, dry_run_bytes, slot_ms_per_gb, usd_per_tb, usd_per_slot_hour),
        )
    )


def cube_plan_outputs(
    outputs: Sequence[StrPath] | StrPath | None = None,
    *,
    model: StrPath | None = None,
    request: StrPath | None = None,
    contracts: StrPath | None = None,
    policy: str | None = None,
    schema: StrPath | None = None,
    config: StrPath | None = None,
    stats: Sequence[StrPath] | None = None,
    dry_run_bytes: StrPath | None = None,
    slot_ms_per_gb: float | None = None,
    usd_per_tb: float | None = None,
    usd_per_slot_hour: float | None = None,
) -> dict[str, Any]:
    """Plan shared cubes for the outputs of ``kumosql/output-spec/v1`` specs over a Malloy model
    (``kumosql cube-plan --outputs``).

    ``outputs`` are output-spec files or folders (in a folder, files that declare neither
    ``spec: kumosql/output-spec/v1`` nor ``version: 1`` with ``measures`` are skipped); they are
    planned together. A flat spec's products (layout, row families, KPIs, checks, assertions and
    SQL) are in ``semantic.products``. ``model`` is the
    folder of ``.malloy`` files their sources come from. ``config`` is the path of a
    ``kumosql.yaml`` file (no file is discovered): ``semantic.output_specs``,
    ``semantic.models`` and ``schema`` fill what is not passed, and its Malloy ignore globs leave
    model files out. ``request`` is an optional ``kumosql/cube-plan-request/v1`` file planned
    with the specs; ``schema`` a table schema snapshot telling nested ``STRUCT.field`` paths from
    join aliases. ``contracts``, ``policy`` and the cost inputs are as for :func:`cube_plan`.
    Returns a ``kumosql/cube-plan/v1`` document with a ``semantic`` section. Nothing is run.
    """
    if policy is not None and not isinstance(policy, str):
        raise TypeError("policy must be a string or None")
    if isinstance(outputs, (str, os.PathLike)):
        outputs = [outputs]
    return _document(
        _native.cube_plan_outputs(
            list(outputs) if outputs else None,
            model,
            request,
            contracts,
            policy,
            schema,
            config,
            *_cost_args(stats, dry_run_bytes, slot_ms_per_gb, usd_per_tb, usd_per_slot_hour),
        )
    )


def prove(
    left: str,
    right: str,
    *,
    same_tie_breaking: bool = False,
    contracts: StrPath | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
    admit: str | None = None,
    data: str | None = None,
    as_of: str | None = None,
    record: StrPath | None = None,
    assume_assertions: bool = False,
) -> dict[str, Any]:
    """Prove query equivalence under optional assumptions from a JSON or YAML manifest or facts report.

    Opt in to same_tie_breaking only if ties break identically on both sides.
    Read status together with assumptions, assumption_details, contract_assumptions and
    excluded_contracts. ``admit`` is a comma-separated list of assumption categories that
    ``admission.permitted`` may rest on (universal, execution, data, user) and ``data`` is
    refuse, authorize or require_check_sql; the default admits none.

    ``assumption_sql`` holds a read-only check query per data assumption (and an explanation
    per execution assumption); nothing is run. ``as_of`` (a timestamp, ``auto`` or ``@as_of``)
    pins the table reads of those queries ``FOR SYSTEM_TIME AS OF`` one snapshot, as in
    ``semantic_parity``.

    ``record`` is a file path: when given, a replayable proof record (see :func:`replay`) is
    written there with both queries and the declarations the proof ran under. It holds SQL, and
    nothing is written without it. The result's ``record`` field is always present.
    """
    return _document(
        _native.prove(
            left,
            right,
            same_tie_breaking,
            contracts,
            *_schema_args(schema, schema_text),
            admit,
            data,
            as_of,
            record,
            assume_assertions=bool(assume_assertions),
        )
    )


def replay(
    record: StrPath,
    *,
    contracts: StrPath | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Re-check a proof record written by ``kumosql prove --record`` offline.

    Returns a ``kumosql/replay/v1`` document: ``verdict`` is ``still_holds`` or
    ``invalidated``. ``contracts`` and ``schema`` replace the declarations stored in the record
    with the current ones.
    """
    return _document(
        _native.replay(record, contracts, *_schema_args(schema, schema_text))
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


def to_sqlx(
    path: StrPath | None = None,
    *,
    sql: str | None = None,
    project: StrPath | None = None,
    conventions: StrPath | None = None,
    documented_keys: Sequence[StrPath] = (),
) -> dict[str, Any]:
    """Convert SQL (a workbook, a job's script, DDL and DML) to Dataform SQLX files
    (``kumosql to-sqlx``).

    Give exactly one of ``path``, a SQL file read as UTF-8, and ``sql``, SQL text. Returns a
    ``kumosql/to-sqlx/v1`` document: ``files`` (each ``{"path": "definitions/....sqlx",
    "contents": ...}``) and ``warnings``. Nothing is written to disk.

    With ``project``, a Dataform project folder, the tables it declares become ``${ref(...)}``
    calls in its style, each model gets config whose fields name their sources, and an existing
    model that provably returns the query is reported (``project`` in the document).
    ``conventions`` is a YAML convention file and ``documented_keys`` documentation pages;
    both need ``project``.
    """
    if (path is None) == (sql is None):
        raise TypeError("give exactly one of path and sql")
    if sql is not None and not isinstance(sql, str):
        raise TypeError("sql must be a string")
    if isinstance(documented_keys, (str, os.PathLike)):
        raise TypeError("pass documented_keys as a sequence of paths")
    if project is None and (conventions is not None or documented_keys):
        raise TypeError("conventions and documented_keys need project")
    return _document(
        _native.to_sqlx(
            path,
            sql,
            project,
            conventions,
            [os.fspath(p) for p in documented_keys],
        )
    )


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


def catalog_import(paths: StrPath | Sequence[StrPath]) -> dict[str, Any]:
    """Import OpenMetadata entity documents (``.json``, ``.yaml`` or ``.yml`` files, or folders of
    them) into a ``kumosql/catalog/v1`` catalog (``kumosql catalog import``).

    Reads only the paths given; nothing is fetched over the network and nothing is written. The
    catalog is the ``catalog`` member of the returned ``kumosql/catalog-import/v1`` document, beside
    validation ``findings``, the entities ``skipped`` and the server-managed ``ignored_fields``.
    """
    if isinstance(paths, (str, os.PathLike)):
        paths = [paths]
    return _document(_native.catalog_import([os.fspath(p) for p in paths]))


def change_report(
    base: StrPath,
    head: StrPath,
    schema: Schema | None = None,
    *,
    schema_text: str | None = None,
    base_compiled: StrPath | None = None,
    head_compiled: StrPath | None = None,
    repo: StrPath | None = None,
    stats: Sequence[StrPath] | None = None,
    dry_run_bytes: StrPath | None = None,
    slot_ms_per_gb: float | None = None,
    usd_per_tb: float | None = None,
    usd_per_slot_hour: float | None = None,
    usage: Sequence[StrPath] = (),
) -> dict[str, Any]:
    """Compare two Dataform project states, optionally using the same schema for both.

    With ``stats`` (statistics exports such as ``bq show --format=json`` output),
    ``dry_run_bytes`` (a file of dry-run bytes by action key or query hash) or rates
    (``slot_ms_per_gb``, ``usd_per_tb``, ``usd_per_slot_hour``), every change gets a
    ``cost_estimate`` with the bytes, slot time and money of the model before and after, each
    with its source or the input that is missing.

    ``base`` and ``head`` are each a folder or a git revision of a local repository
    (``"origin/main"``, ``"HEAD~2"``, a tag, a commit id; ``"git:<name>"`` forces a revision).
    A revision is read read-only from the git object store with the ``git`` program: nothing is
    fetched, checked out or written, and the working tree is ignored. ``repo`` is a folder inside
    the repository, which is also the project folder inside every revision (default: the folder
    side, else the current folder). The document records ``snapshots`` (the commit of each side).
    ``base_compiled`` and ``head_compiled`` are ``dataform compile --json`` files of each side.
    ``usage`` names usage exports of readers outside the project (see :func:`usage`): each change
    then lists the consumers it reaches as ``external_consumers``.
    """
    return _document(
        _native.change_report(
            base,
            head,
            *_schema_args(schema, schema_text),
            base_compiled,
            head_compiled,
            repo,
            *_cost_args(stats, dry_run_bytes, slot_ms_per_gb, usd_per_tb, usd_per_slot_hour),
            list(usage),
        )
    )


def untangle(
    project_dir: StrPath,
    *,
    compare: StrPath | None = None,
    usage: StrPath | None = None,
    generated_tags: Sequence[str] = (),
    generated_paths: Sequence[str] = (),
    schema: Schema | None = None,
    schema_text: str | None = None,
    compiled: StrPath | None = None,
    compare_compiled: StrPath | None = None,
    repo: StrPath | None = None,
    group_by: Sequence[str] = (),
    top: int | None = None,
    all_findings: bool = False,
    min_nodes: int | None = None,
    kinds: Sequence[str] = (),
    suppressions: StrPath | None = None,
    today: str | None = None,
    tag_groups: Mapping[str, Sequence[str]] | None = None,
    score_weights: Mapping[str, float] | None = None,
    stats: Sequence[StrPath] | None = None,
    dry_run_bytes: StrPath | None = None,
    slot_ms_per_gb: float | None = None,
    usd_per_tb: float | None = None,
    usd_per_slot_hour: float | None = None,
) -> dict[str, Any]:
    """Score pipeline complexity, duplication, pure reshape wrappers and DAG tangle
    (``kumosql untangle``).

    ``stats``, ``dry_run_bytes`` and the rates (the ``cost_rates`` keys of ``kumosql.yaml``,
    which Python does not read) add ``model_costs``: the estimated bytes, slot time and money of
    each model beside its score, each with its source or the input that is missing. No score
    changes.

    ``project_dir`` and ``compare`` are each a folder or a git revision (see :func:`change_report`);
    ``repo`` is the folder inside the repository that revisions are read from.

    ``group_by`` takes ``"tag"``, ``"tag-group"``, ``"folder"`` and ``"schema"`` (any number);
    ``tag_groups`` (group name to tags) and ``score_weights`` (axis to multiplier) are the
    ``kumosql.yaml`` keys of the same names, which Python does not read. ``top`` lists that many
    findings (default 50), ``all_findings=True`` lists them all. ``min_nodes`` and ``kinds`` filter
    the list, ``suppressions`` is a local YAML or JSON file, and ``today`` (``YYYY-MM-DD``) is the
    date its expiries are compared with (default: the system date, UTC).

    Returns a ``kumosql/untangle/v1`` document.
    """
    if isinstance(generated_tags, str):
        raise TypeError("generated_tags must be a sequence of strings, not a single string")
    if isinstance(generated_paths, str):
        raise TypeError("generated_paths must be a sequence of strings, not a single string")
    if isinstance(group_by, str):
        raise TypeError("group_by must be a sequence of strings, not a single string")
    if isinstance(kinds, str):
        raise TypeError("kinds must be a sequence of strings, not a single string")
    if all_findings and top is not None:
        raise TypeError("give top or all_findings, not both")
    return _document(
        _native.untangle(
            project_dir,
            compare,
            usage,
            list(generated_tags) if generated_tags else None,
            list(generated_paths) if generated_paths else None,
            *_schema_args(schema, schema_text),
            compiled,
            compare_compiled,
            repo,
            list(group_by) if group_by else None,
            0 if all_findings else top,
            min_nodes,
            list(kinds) if kinds else None,
            suppressions,
            today,
            {k: list(v) for k, v in tag_groups.items()} if tag_groups else None,
            dict(score_weights) if score_weights else None,
            *_cost_args(stats, dry_run_bytes, slot_ms_per_gb, usd_per_tb, usd_per_slot_hour),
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
    config: StrPath | None = None,
) -> dict[str, Any]:
    """Run one supported MCP tool locally on a Dataform project, without a server.

    ``config`` is the path of a ``kumosql.yaml`` file (no file is discovered): the semantic
    tools (``check_fd_contracts``, ``check_stand_ins``, ``semantic_coverage``, ``cube_plan``)
    read its ``semantic:`` paths when a call names no input of its own. Path arguments may name
    files inside ``project_dir`` or inside those configured paths.
    """
    payload = json.dumps({} if arguments is None else arguments, allow_nan=False)
    return _document(
        _native.mcp_call(project_dir, tool, payload, *_schema_args(schema, schema_text), config)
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
    legacy_sql: str = "",
    replacement_sql: str | None = None,
    *,
    columns: Sequence[str] | None = None,
    star: StrPath | None = None,
    workbook: StrPath | None = None,
    contracts: StrPath | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
    same_tie_breaking: bool = False,
    congruence: bool = False,
    shared_choice: bool = False,
    admit: str | None = None,
    data: str | None = None,
    as_of: str | None = None,
    key: Sequence[str] = (),
    float_tolerance: str | None = None,
    known_differences: StrPath | None = None,
    old_model: str | None = None,
    new_model: str | None = None,
    model: str | None = None,
    replaces: str | None = None,
    project: StrPath | None = None,
    base: StrPath | None = None,
    head: StrPath | None = None,
    repo: StrPath | None = None,
    compiled: StrPath | None = None,
    inline_left: Sequence[str] = (),
    inline_right: Sequence[str] = (),
) -> dict[str, Any]:
    """Check semantic information parity between ``legacy_sql`` and a replacement SQL query
    or ``star`` specification file (``kumosql semantic-parity``).

    ``congruence`` proves an edit by its changed subtrees plus an identical context;
    ``shared_choice`` also states that the engine makes the same arbitrary choice for identical
    inputs, so an unchanged tie-dependent clause does not block the proof.

    ``as_of`` (``"auto"``, ``"@as_of"`` or a timestamp) reads every base table of
    ``reconciliation_sql`` ``FOR SYSTEM_TIME AS OF`` one value; ``key`` joins the two sides on a
    business key; ``float_tolerance`` (``"abs:1e-6"``, ``"rel:1e-6"`` or a bare absolute number,
    needs ``key``) applies to FLOAT64 and NUMERIC columns only. Without them the SQL is
    unchanged.

    ``known_differences`` is a YAML or JSON file of accepted differences (see
    ``docs/known-differences.md``): a pair that differs only inside its entries is
    ``known_difference``, with the entry ids under ``known_differences``; ``old_model`` and
    ``new_model`` name the models the entries' ``models`` are matched against.

    ``model`` takes both sides from models of the project folder ``project`` (default: the
    current folder) instead of SQL: ``model`` with ``replaces`` compares two models, and
    ``model`` with ``base`` and/or ``head`` (folders or git revisions, read with ``git``
    read-only; ``repo`` is a folder in the repository) compares one model across two states.
    ``compiled`` is a compiled Dataform graph. ``inline_left`` and ``inline_right`` fold
    intermediate models (or ``"all"``) into a side. The resolved SQL, file and revision of each
    side are in ``left`` and ``right``; ``old_model`` and ``new_model`` default to the models.

    Returns a ``kumosql/semantic-parity/v1`` document. ``broken`` means a demonstrated difference
    (with a ``counterexample`` when the prover found one); a suspected one is ``unproven``, to be
    settled by running ``reconciliation_sql``.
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
            congruence,
            shared_choice,
            admit,
            data,
            as_of,
            list(key),
            float_tolerance,
            known_differences,
            old_model,
            new_model,
            model,
            replaces,
            project,
            base,
            head,
            repo,
            compiled,
            list(inline_left),
            list(inline_right),
        )
    )


def _json_arg(
    value: StrPath | Mapping[str, Any] | None, kind: str = "bad_input"
) -> tuple[StrPath | None, str | None]:
    if value is None:
        return None, None
    if isinstance(value, Mapping):
        return None, _json_text(value, _native.MAX_PARITY_JSON_BYTES, kind)
    if isinstance(value, (str, os.PathLike)):
        return value, None
    raise TypeError("pass a JSON mapping, a file path, or None")


def sql_complexity(sql: str) -> dict[str, Any]:
    """Structural complexity score and breakdown for SQL or SQLX (``kumosql sql-complexity``)."""
    return _document(_native.sql_complexity(sql))


def sql_validate(sql: str, *, max_chars: int | None = None) -> dict[str, Any]:
    """Validate that ``sql`` is a single read-only SELECT statement (``kumosql sql-validate``)."""
    return _document(_native.sql_validate(sql, max_chars))


def sql_script(sql: str, *, tables: bool = False) -> dict[str, Any]:
    """Split and classify GoogleSQL script statements (``kumosql sql-script``).

    ``tables`` lists the tables the script reads and writes by name.
    """
    return _document(_native.sql_script(sql, tables))


def translate_duckdb(
    sql: str, *, bindings: StrPath | Mapping[str, Any] | None = None
) -> dict[str, Any]:
    """Offline AST translation from GoogleSQL or static SQLX to DuckDB SQL (``kumosql translate-duckdb``)."""
    path, text = _json_arg(bindings)
    return _document(_native.translate_duckdb(sql, path, text))


def eval_sql(
    sql: str,
    tables: StrPath | Mapping[str, Any] | None = None,
    *,
    time_zone: str | None = None,
    now_micros: int | None = None,
) -> dict[str, Any]:
    """Evaluate GoogleSQL or static SQLX in memory over JSON table rows (``kumosql eval``)."""
    path, text = _json_arg(tables)
    return _document(_native.eval_sql(sql, path, text, time_zone, now_micros))


def facts_propagate(
    dir: StrPath,
    *,
    contracts: StrPath | None = None,
    policy: str = "contractual",
    now: int | None = None,
    max_age_seconds: int | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Propagate admitted contract facts through a Dataform project (``kumosql facts-propagate``)."""
    return _document(
        _native.facts_propagate(
            dir, contracts, policy, now, max_age_seconds, *_schema_args(schema, schema_text)
        )
    )


def contracts_admit(
    contracts: StrPath,
    *,
    policy: str = "analysis",
    now: int | None = None,
    max_age_seconds: int | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
    data: str | None = None,
    assume_assertions: bool = False,
) -> dict[str, Any]:
    """Admit a JSON/YAML contract manifest or saved facts report (``kumosql contracts-admit``)."""
    return _document(
        _native.contracts_admit(
            contracts, policy, now, max_age_seconds, *_schema_args(schema, schema_text),
            data=data,
            assume_assertions=bool(assume_assertions),
        )
    )


def simplify_fd(
    sql: str,
    *,
    fds: StrPath | Mapping[str, Any] | None = None,
    representative: str = "auto",
    distinct: bool = True,
    partition_by: bool = True,
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Simplify a query using functional dependencies and unique keys (``kumosql simplify-fd``)."""
    path, text = _json_arg(fds)
    return _document(
        _native.simplify_fd(
            sql, path, text, representative, bool(distinct), bool(partition_by),
            *_schema_args(schema, schema_text),
        )
    )


def ties(
    sql: str,
    *,
    facts: StrPath | Mapping[str, Any] | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Inspect a query for tie-dependent operations (``kumosql ties``)."""
    path, text = _json_arg(facts)
    return _document(_native.ties(sql, path, text, *_schema_args(schema, schema_text)))


def pipeline_graph(
    dir: StrPath, schema: Schema | None = None, *, schema_text: str | None = None
) -> dict[str, Any]:
    """Return a Dataform project DAG with layers, roots, leaves, and cycles (``kumosql pipeline-graph``)."""
    return _document(_native.pipeline_graph(dir, *_schema_args(schema, schema_text)))


def impact(
    dir: StrPath,
    table: str,
    column: str | None = None,
    *,
    kind: str | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Assess downstream impact for changing a table or column (``kumosql impact``)."""
    return _document(_native.impact(dir, table, column, kind, *_schema_args(schema, schema_text)))


def schema_change(dir: StrPath, before: StrPath, after: StrPath) -> dict[str, Any]:
    """Compare before/after schema snapshots against a Dataform project (``kumosql schema-change``)."""
    return _document(_native.schema_change(dir, before, after))


def project_checks(
    dir: StrPath,
    *,
    check: str | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Run static repository checks on a Dataform project (``kumosql project-checks``)."""
    return _document(_native.project_checks(dir, check, *_schema_args(schema, schema_text)))


def column_docs(
    dir: StrPath,
    *,
    table: str | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Extract column documentation and coverage metrics (``kumosql column-docs``)."""
    return _document(_native.column_docs(dir, table, *_schema_args(schema, schema_text)))


def coverage(
    dir: StrPath,
    *,
    thresholds: StrPath | Mapping[str, Any] | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Report pipeline coverage metrics and optional release-gate status (``kumosql coverage``)."""
    path, text = _json_arg(thresholds)
    return _document(_native.coverage(dir, path, text, *_schema_args(schema, schema_text)))


@overload
def warehouse_lineage(
    *,
    jobs: Sequence[StrPath] = ...,
    project: StrPath | None = ...,
    columns: StrPath | None = ...,
    roots: Sequence[str] = ...,
    targets: Sequence[str] = ...,
    rows: str = ...,
    window_start: str | None = ...,
    window_end: str | None = ...,
    schema: Schema | None = ...,
    schema_text: str | None = ...,
    format: Literal["json"] = ...,
    chains: str = ...,
    compact: bool = ...,
    detail_job_ids: int | None = ...,
) -> dict[str, Any]: ...
@overload
def warehouse_lineage(
    *,
    jobs: Sequence[StrPath] = ...,
    project: StrPath | None = ...,
    columns: StrPath | None = ...,
    roots: Sequence[str] = ...,
    targets: Sequence[str] = ...,
    rows: str = ...,
    window_start: str | None = ...,
    window_end: str | None = ...,
    schema: Schema | None = ...,
    schema_text: str | None = ...,
    format: Literal["jsonl"],
    chains: str = ...,
    compact: bool = ...,
    detail_job_ids: int | None = ...,
) -> list[dict[str, Any]]: ...
def warehouse_lineage(
    *,
    jobs: Sequence[StrPath] = (),
    project: StrPath | None = None,
    columns: StrPath | None = None,
    roots: Sequence[str] = (),
    targets: Sequence[str] = (),
    rows: str = "per_writer",
    window_start: str | None = None,
    window_end: str | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
    format: str = "json",
    chains: str = "inline",
    compact: bool = False,
    detail_job_ids: int | None = None,
) -> dict[str, Any] | list[dict[str, Any]]:
    """Build a warehouse column lineage table from local job exports (``kumosql warehouse-lineage``).

    ``format="jsonl"`` returns the records of the JSON-lines form (a ``header``, ``inputs``, ``summary``,
    then one record per table, column row and shared chain step) as a list of dicts, in the order
    the CLI prints them. ``chains`` is ``"inline"`` (the default), ``"shared"`` (each step once in
    ``chain_steps``, rows list ``chain_refs``) or ``"omit"``. ``compact`` leaves out detail that grows with
    the graph rather than the targets. ``detail_job_ids`` caps the job ids a table's detail lists.
    """
    if isinstance(jobs, (str, os.PathLike)):
        raise TypeError("pass jobs as a sequence of paths, not a single path")
    if isinstance(roots, str):
        raise TypeError("pass roots as a sequence of strings, not a single string")
    if isinstance(targets, str):
        raise TypeError("pass targets as a sequence of strings, not a single string")
    result = _native.warehouse_lineage(
        list(jobs),
        project,
        columns,
        list(roots),
        list(targets),
        rows,
        window_start,
        window_end,
        *_schema_args(schema, schema_text),
        format,
        chains,
        compact,
        detail_job_ids,
    )
    if format == "jsonl":
        return _records(result)
    return _document(result)


def table_profile(
    project_dir: StrPath | None = None,
    *,
    sql: str | None = None,
    assume_grain: Sequence[str] = (),
    role: Sequence[str] = (),
    schema: Schema | None = None,
    schema_text: str | None = None,
    compiled: StrPath | None = None,
) -> dict[str, Any]:
    """Profile a Dataform project or single SQL query with roles and source grains."""
    if isinstance(assume_grain, str) or isinstance(role, str):
        raise TypeError("assume_grain and role must be sequences of strings")
    return _document(
        _native.table_profile(
            project_dir,
            sql,
            list(assume_grain),
            list(role),
            *_schema_args(schema, schema_text),
            compiled,
        )
    )


def duplicates(
    project_dir: StrPath,
    *,
    min_nodes: int = 12,
    threshold: float = 0.7,
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Find exact canonical duplicates and near-duplicate clusters across a Dataform project."""
    return _document(
        _native.duplicates(
            project_dir, min_nodes, threshold, *_schema_args(schema, schema_text)
        )
    )


def overlap(
    project_dir: StrPath,
    *,
    model: str | None = None,
    sql: str | None = None,
    assume_grain: Sequence[str] = (),
    min_coverage: float | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
    compiled: StrPath | None = None,
) -> dict[str, Any]:
    """Check overlap between a model or SQL query and models in a Dataform project."""
    if isinstance(assume_grain, str):
        raise TypeError("assume_grain must be a sequence of strings")
    return _document(
        _native.overlap(
            project_dir,
            model,
            sql,
            list(assume_grain),
            min_coverage,
            *_schema_args(schema, schema_text),
            compiled,
        )
    )


def rollups(
    project_dir: StrPath,
    *,
    model: str | None = None,
    sql: str | None = None,
    mappings: Sequence[str] = (),
    assume_grain: Sequence[str] = (),
    min_coverage: float | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
    compiled: StrPath | None = None,
) -> dict[str, Any]:
    """Find finer-grain source tables and derivability for a target model or SQL query."""
    if isinstance(mappings, str) or isinstance(assume_grain, str):
        raise TypeError("mappings and assume_grain must be sequences of strings")
    return _document(
        _native.rollups(
            project_dir,
            model,
            sql,
            list(mappings),
            list(assume_grain),
            min_coverage,
            *_schema_args(schema, schema_text),
            compiled,
        )
    )


def model_reuse(
    query: str,
    model: str,
    *,
    model_name: str = "mv0",
    identity: bool = False,
    unique_keys: dict[str, list[list[str]]] | None = None,
    not_null: dict[str, list[str]] | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
    admit: str | None = None,
    data: str | None = None,
    contracts: StrPath | None = None,
    assume_assertions: bool = True,
) -> dict[str, Any]:
    """Attempt an unconditionally proven rewrite of ``query`` over an existing ``model``."""
    return _document(
        _native.model_reuse(
            query,
            model,
            model_name,
            bool(identity),
            unique_keys or {},
            not_null or {},
            *_schema_args(schema, schema_text),
            admit=admit,
            data=data,
            contracts=contracts,
            assume_assertions=bool(assume_assertions),
        )
    )


def view_candidates(
    project_dir: StrPath | None = None,
    *,
    workload: StrPath | Mapping[str, str] | Sequence[str] | Sequence[Mapping[str, str]] | None = None,
    min_support: int = 2,
    max_tables: int = 4,
    budget: int | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
    compiled: StrPath | None = None,
) -> dict[str, Any]:
    """Mine shared join shapes across a Dataform project or a SQL workload."""
    wl_path: StrPath | None = None
    wl_json: str | None = None
    if isinstance(workload, (Mapping, list, tuple)):
        wl_json = _json_text(workload, _native.MAX_PARITY_INPUT_BYTES, "bad_input")
    elif workload is not None:
        wl_path = workload
    return _document(
        _native.view_candidates(
            project_dir,
            wl_path,
            wl_json,
            min_support,
            max_tables,
            budget,
            *_schema_args(schema, schema_text),
            compiled,
        )
    )


def reconcile_sql(
    left: str,
    right: str,
    keys: Sequence[str],
    *,
    ignore: Sequence[str] = (),
    include_samples: bool = False,
    sample_limit: int = 5,
    standalone: bool = False,
    float_tolerance: float = 1e-12,
    float_relative: float = 1e-9,
    tolerance: str | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
    as_of: str | None = None,
    known_differences: StrPath | None = None,
    old_model: str | None = None,
    new_model: str | None = None,
) -> dict[str, Any]:
    """Generate read-only keyed FULL OUTER JOIN reconciliation SQL (never runs).

    ``known_differences`` (a YAML or JSON file of accepted differences) makes the rows its entries
    account for count as explained; an entry with an expected size gets a check column.
    """
    if isinstance(keys, str) or isinstance(ignore, str):
        raise TypeError("keys and ignore must be sequences of strings")
    return _document(
        _native.reconcile_sql(
            left,
            right,
            list(keys),
            list(ignore),
            bool(include_samples),
            sample_limit,
            bool(standalone),
            float_tolerance,
            float_relative,
            tolerance,
            *_schema_args(schema, schema_text),
            as_of,
            known_differences,
            old_model,
            new_model,
        )
    )


def fingerprint_sql(
    *,
    project_dir: StrPath | None = None,
    before: str | None = None,
    after: str | None = None,
    before_dataset: str | None = None,
    after_dataset: str | None = None,
    columns: Sequence[str] = (),
    label: str | None = None,
    where: str | None = None,
    normalize: Mapping[str, str] | None = None,
    keys: Sequence[str] = (),
    limit: int | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Generate read-only before/after output comparison fingerprint SQL (never runs)."""
    if isinstance(columns, str) or isinstance(keys, str):
        raise TypeError("columns and keys must be sequences of strings")
    return _document(
        _native.fingerprint_sql(
            project_dir,
            before,
            after,
            before_dataset,
            after_dataset,
            list(columns),
            label,
            where,
            dict(normalize) if normalize is not None else {},
            list(keys),
            limit,
            *_schema_args(schema, schema_text),
        )
    )


def key_check_sql(
    table: str,
    keys: Sequence[str],
    *,
    join: str | None = None,
    on: Sequence[str] = (),
    split: str | None = None,
    include_samples: bool = False,
    top: int = 5,
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Generate read-only key uniqueness and optional join fanout check SQL (never runs)."""
    if isinstance(keys, str) or isinstance(on, str):
        raise TypeError("keys and on must be sequences of strings")
    return _document(
        _native.key_check_sql(
            table,
            list(keys),
            join,
            list(on),
            split,
            bool(include_samples),
            top,
            *_schema_args(schema, schema_text),
        )
    )


def join_order(
    sql: str,
    stats: StrPath | Mapping[str, Any],
    *,
    model: str = "cout",
    greedy: bool = False,
) -> dict[str, Any]:
    """Plan join order offline from a query and a JSON/gzip statistics file or mapping."""
    if isinstance(stats, Mapping):
        text = _json_text(stats, _native.MAX_PARITY_INPUT_BYTES, "bad_input")
        return _document(_native.join_order(sql, None, text, model, bool(greedy)))
    return _document(_native.join_order(sql, stats, None, model, bool(greedy)))


def incremental(
    project_dir: StrPath | None = None,
    *,
    sqlx: str | None = None,
    seeds: int = 20,
    batches: int = 4,
    seed: int = 0,
    change_kinds: Sequence[str] = (),
    schema: Schema | None = None,
    schema_text: str | None = None,
    compiled: StrPath | None = None,
) -> dict[str, Any]:
    """Analyze incremental models in a Dataform project or a single SQLX model offline."""
    if isinstance(change_kinds, str):
        raise TypeError("change_kinds must be a sequence of strings")
    return _document(
        _native.incremental(
            project_dir,
            sqlx,
            seeds,
            batches,
            seed,
            list(change_kinds),
            *_schema_args(schema, schema_text),
            compiled,
        )
    )


def ci_check(
    base: StrPath,
    head: StrPath,
    *,
    fail_on_unproven: bool = False,
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Produce a conservative CI check conclusion comparing two local Dataform snapshots."""
    return _document(
        _native.ci_check(base, head, bool(fail_on_unproven), *_schema_args(schema, schema_text))
    )


def consolidate(
    project_dir: StrPath,
    tables: Sequence[str],
    target: str,
    *,
    stable_selection: bool = False,
    timeout_seconds: float | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
    include_generated: bool = False,
    compiled: StrPath | None = None,
    admit: str | None = None,
    data: str | None = None,
    contracts: StrPath | None = None,
    assume_assertions: bool = True,
    migrate_assertions: bool = False,
    usage: Sequence[StrPath] | None = None,
    allow_delete: Sequence[str] | None = None,
) -> dict[str, Any]:
    """Dry-run consolidation proposal folding ``tables`` into ``target`` (never writes files).

    ``admit`` takes ``universal``, ``data`` and ``execution`` (comma-separated).
    ``migrate_assertions=True`` settles the inline assertions of the folded tables and rewrites
    the standalone assertions that read them, as proposals. A folded table that one of the
    ``usage`` exports names is refused unless ``allow_delete`` names it.
    """
    if isinstance(tables, str):
        raise TypeError("tables must be a sequence of strings")
    if isinstance(usage, (str, os.PathLike)):
        raise TypeError("usage must be a sequence of paths")
    if isinstance(allow_delete, str):
        raise TypeError("allow_delete must be a sequence of strings")
    return _document(
        _native.consolidate(
            project_dir,
            list(tables),
            target,
            bool(stable_selection),
            timeout_seconds,
            *_schema_args(schema, schema_text),
            bool(include_generated),
            compiled,
            admit=admit,
            data=data,
            contracts=contracts,
            assume_assertions=bool(assume_assertions),
            migrate_assertions=bool(migrate_assertions),
            usage=[os.fspath(p) for p in usage or ()],
            allow_delete=list(allow_delete or ()),
        )
    )


def shared_models(
    project_dir: StrPath,
    *,
    group_id: str | None = None,
    name: str | None = None,
    kind: str | None = None,
    min_nodes: int = 12,
    conventions: StrPath | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
    compiled: StrPath | None = None,
    tiers: bool = False,
    near_duplicates: bool = False,
) -> dict[str, Any]:
    """Dry-run repeated-CTE detection and shared-model extraction proposals (never writes files).

    With ``tiers=True`` every group is also placed in a tier (``proved``, ``conditional`` ranked
    after the proved ones with the ``unlockers`` that would settle each, ``unknown`` or
    ``refuted``). Placing an extractable group checks its patch, so it costs a proof per group.

    With ``near_duplicates=True`` the result also has ``near_duplicate_groups``: a shared superset
    model for each near-duplicate cluster (an extra column, an extra filter, a different
    constant), with a thin caller per variant proved equal to it. Only proven groups carry SQL.
    """
    return _document(
        _native.shared_models(
            project_dir,
            group_id,
            name,
            kind,
            min_nodes,
            conventions,
            *_schema_args(schema, schema_text),
            compiled,
            bool(tiers),
            bool(near_duplicates),
        )
    )


def minimize(
    tables: StrPath | Mapping[str, str],
    protect: Sequence[str],
    *,
    factor: bool = False,
    lower_score_only: bool = False,
    max_seconds: float | None = None,
    max_steps: int | None = None,
    timeout_seconds: float | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
    work_budget: int | None = None,
    proof_cache: StrPath | None = None,
    max_sql_bytes: int | None = None,
    compiled: StrPath | None = None,
    admit: str | None = None,
) -> dict[str, Any]:
    """Dry-run table minimization over a ``{name: sql}`` file or mapping (never writes files).

    ``max_sql_bytes`` (1 to 67108864; default 200000) caps the SQL of one table: a move that makes a
    table longer is rejected as ``sql_too_large``. The result reports the cap in effect as
    ``max_sql_bytes`` and every rejected move by reason as ``rejections``.

    ``work_budget`` limits the search in units of prover work, so equal inputs and an equal
    budget give equal output. ``proof_cache`` is a folder to remember proofs in across runs (the
    only file operation, created if missing); the result then reports ``proof_cache`` with its
    hit rate. Nothing is cached without it.

    ``compiled`` is a ``dataform compile --json`` file: the columns it resolves for the tables the
    given tables read (and do not define) are used when ``schema`` does not list them. Only names
    are taken: never a key or NOT NULL column. ``column_sources`` counts the tables whose columns
    were ``declared``, ``compiled``, ``inferred`` or ``unknown``.

    ``admit`` is a comma-separated list of assumption categories a kept step may rest on:
    ``universal`` (runtime errors are not modeled), ``data`` (declared keys and NOT NULL columns of
    ``schema``) and ``execution``. With ``execution``, tables whose only nondeterminism is
    stable-per-query calls (``CURRENT_DATE()``, ``CURRENT_TIMESTAMP()``, ``SESSION_USER()``, ...)
    may be rewritten, and every proof that relies on them lists the ``stable_query`` assumption.
    ``RAND()``, ``GENERATE_UUID()``, ``TABLESAMPLE``, ``ANY_VALUE``, unordered ``ARRAY_AGG`` or
    ``STRING_AGG`` and ``LIMIT`` stay refused. ``user`` is refused; the default admits none.
    """
    if isinstance(protect, str):
        raise TypeError("protect must be a sequence of strings")
    t_path: StrPath | None = None
    t_json: str | None = None
    if isinstance(tables, Mapping):
        t_json = _json_text(tables, _native.MAX_PARITY_INPUT_BYTES, "bad_input")
    else:
        t_path = tables
    return _document(
        _native.minimize(
            list(protect),
            t_path,
            t_json,
            bool(factor),
            bool(lower_score_only),
            max_seconds,
            max_steps,
            timeout_seconds,
            *_schema_args(schema, schema_text),
            work_budget,
            proof_cache,
            _max_sql_bytes(max_sql_bytes),
            compiled,
            admit,
        )
    )


def reduce(
    project_dir: StrPath,
    keep: Sequence[str] | None = None,
    *,
    keep_assertions: bool | str = False,
    strict: bool = False,
    no_rewrite: bool = False,
    no_factor: bool = False,
    new_table_type: str = "view",
    max_seconds: float | None = None,
    timeout_seconds: float | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
    compiled: StrPath | None = None,
    include_generated: bool = False,
    keep_file: StrPath | None = None,
    usage: Sequence[StrPath] | None = None,
    allow_delete: Sequence[str] | None = None,
    protect_schemas: Sequence[str] | None = None,
    protect_names: Sequence[str] | None = None,
    preview: bool = False,
    exclude_moves: Sequence[str] | None = None,
    pin: Sequence[str] | None = None,
    work_budget: int | None = None,
    max_attempts: int | None = None,
    resume: StrPath | None = None,
    proof_cache: StrPath | None = None,
    max_sql_bytes: int | None = None,
    admit: str | None = None,
    migrate_assertions: bool = False,
    data: str | None = None,
    contracts: StrPath | None = None,
    assume_assertions: bool = True,
    stand_ins: Sequence[StrPath] | None = None,
) -> dict[str, Any]:
    """Dry-run project reduction proposal (never calls ``apply()`` and never writes files).

    ``max_sql_bytes`` (1 to 67108864; default 200000) caps the SQL of one table in the rewrite
    search and the final proof: a move that makes a table longer is rejected as ``sql_too_large``.
    The result reports the cap in effect as ``max_sql_bytes`` and every rejected move by reason as
    ``rejections`` (``rejected_moves`` keeps a few examples with their text).

    ``compiled`` is a ``dataform compile --json`` file; patches still edit the original ``.sqlx``.
    A file whose header marks it as generated is left as written unless ``include_generated``
    is true.

    ``keep_assertions`` is ``False`` (the default: an assertion goes only when it checks nothing a
    kept action reads, and the result says why), ``True`` (the same) or ``"strict"`` (no assertion
    is dropped). The result lists ``retained_assertions`` with what keeps each one.

    An intermediate table with inline ``assertions`` (``uniqueKey``, ``nonNull``,
    ``rowConditions``) may be folded away when a table that stays is proved to return the same
    rows on the checked columns and already states its checks. With ``migrate_assertions`` it may
    also go when its checks can move: into the config of such a table, or else into new standalone
    assertion files over its own query. ``migrated_assertions`` lists where each check went
    (``status`` ``subsumed`` or ``migrated``). ``migrate_assertions`` has no effect with
    ``keep_assertions="strict"``.

    ``keep`` may contain ``"auto"``: it keeps every action that only assertions read (or nothing
    reads). Every table a ``usage`` export names (CSV or JSON as ``untangle`` reads it, or a
    ``kumosql assets`` report) and every action matching ``protect_schemas`` or ``protect_names``
    globs stays, unless ``allow_delete`` names it. ``keep_file`` reuses the ``keep_set`` of an
    earlier result (``{"explicit": [...], "auto_roots": {"no_readers": [...], "usage_exports":
    [...], "protected": [...]}}``, or the whole result). ``keep`` may be left out when ``usage``,
    ``protect_schemas``, ``protect_names`` or ``keep_file`` gives a root; with no root at all the
    result is a ``bad_arguments`` error. With ``preview`` nothing is proved or patched: the result lists every planned
    deletion and fold, grouped by reason, with its evidence.

    ``exclude_moves`` leaves moves out of the rewrite search (ids from the ``move_details`` of an
    earlier result, or the text of a move); ``pin`` keeps actions exactly as written.

    ``work_budget`` limits the rewrite search in units of prover work, so equal inputs and an
    equal budget give equal output; ``max_attempts`` limits it in prover checks and, with
    ``resume`` (a state file that is read and written), makes an interrupted search resume
    exactly. ``proof_cache`` is a folder to remember proofs in across runs (created if missing;
    the result's ``proof_cache`` has the hit rate). Nothing is cached or written without them.

    ``admit`` is a comma-separated list of assumption categories a kept step may rest on:
    ``universal`` (runtime errors are not modeled), ``data`` (declared keys and NOT NULL columns of
    ``schema``) and ``execution``. With ``execution``, tables whose only nondeterminism is
    stable-per-query calls (``CURRENT_DATE()``, ``CURRENT_TIMESTAMP()``, ``SESSION_USER()``, ...)
    may be rewritten, and every proof that relies on them lists the ``stable_query`` assumption.
    ``RAND()``, ``GENERATE_UUID()``, ``TABLESAMPLE``, ``ANY_VALUE``, unordered ``ARRAY_AGG`` or
    ``STRING_AGG`` and ``LIMIT`` stay refused. ``user`` is refused; the default admits none.

    ``stand_ins`` names ``kumosql/stand-in/v1`` contract files (JSON or YAML), header-less
    equivalence files (``version: 1`` and a ``contracts`` list) or folders of them (other contract
    kinds in a folder are skipped). A reader of a contract's ``stand_in`` table
    that reads only its ``keys`` and ``column_map`` columns is rewritten onto its ``canonical``
    table (mapped columns renamed, output names kept; a contract with expression mappings, renamed
    keys or a ``canonical_scope`` reads a derived table over the canonical table), so a stand-in
    nothing kept reads any more is dropped with whatever only it reads. The rewrite rests on the contract, a data assumption: it
    is applied only with ``data`` in ``admit``, and listed in ``stand_in_rewrites`` and in the
    ``assumptions`` of the proofs that rest on it. Every refusal (without ``data``, a reader outside
    the contract, ``subset``/``superset`` key coverage, a tolerance, unverified ``preconditions`` or
    ``stand_in_scope``, a ``pivot``, ``stand_in_function`` or stand-in-grouped contract) is
    listed in ``stand_in_checks`` with the contract's read-only check SQL.
    """
    if keep is None:
        keep = ()
    if isinstance(keep, str):
        raise TypeError("keep must be a sequence of strings")
    if isinstance(keep_assertions, str) and keep_assertions not in ("strict", "guarding"):
        raise ValueError('keep_assertions must be a bool, "guarding" or "strict"')
    for name, value in (
        ("stand_ins", stand_ins),
        ("usage", usage),
        ("allow_delete", allow_delete),
        ("protect_schemas", protect_schemas),
        ("protect_names", protect_names),
        ("exclude_moves", exclude_moves),
        ("pin", pin),
    ):
        if isinstance(value, str):
            raise TypeError(f"{name} must be a sequence of strings")
    return _document(
        _native.reduce(
            project_dir,
            list(keep),
            bool(keep_assertions),
            bool(strict),
            bool(no_rewrite),
            bool(no_factor),
            new_table_type,
            max_seconds,
            timeout_seconds,
            *_schema_args(schema, schema_text),
            compiled,
            bool(include_generated),
            keep_file,
            None if usage is None else list(usage),
            None if allow_delete is None else list(allow_delete),
            None if protect_schemas is None else list(protect_schemas),
            None if protect_names is None else list(protect_names),
            bool(preview),
            keep_assertions == "strict",
            None if exclude_moves is None else list(exclude_moves),
            None if pin is None else list(pin),
            work_budget,
            max_attempts,
            resume,
            proof_cache,
            _max_sql_bytes(max_sql_bytes),
            admit,
            bool(migrate_assertions),
            data=data,
            contracts=contracts,
            assume_assertions=bool(assume_assertions),
            stand_ins=None if stand_ins is None else list(stand_ins),
        )
    )


def advisor(
    project_dir: StrPath,
    *,
    jobs: StrPath | None = None,
    sizes: StrPath | None = None,
    refresh_per_day: float | None = None,
    days: float | None = None,
    budget_bytes: float | None = None,
    limit: int | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
    compiled: StrPath | None = None,
) -> dict[str, Any]:
    """Offline materialization, incremental-fit, and cost advisor over a Dataform project."""
    return _document(
        _native.advisor(
            project_dir,
            jobs,
            sizes,
            refresh_per_day,
            days,
            budget_bytes,
            limit,
            *_schema_args(schema, schema_text),
            compiled,
        )
    )


def metric_definition(
    project_dir: StrPath,
    *,
    model: str | None = None,
    column: str | None = None,
    assume_grain: Sequence[str] = (),
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """The canonical definition of every output column of a Dataform project, or of one model or column."""
    if isinstance(assume_grain, str):
        raise TypeError("assume_grain must be a sequence of strings")
    return _document(
        _native.metric_definition(
            project_dir,
            model,
            column,
            list(assume_grain),
            *_schema_args(schema, schema_text),
        )
    )


def metric_diff(
    project_dir: StrPath,
    *,
    left: str,
    right: str,
    assume_grain: Sequence[str] = (),
    schema: Schema | None = None,
    schema_text: str | None = None,
    compiled: StrPath | None = None,
) -> dict[str, Any]:
    """How two output columns (``"model.column"``) differ as metrics: typed differences with severity, fragments and locations on both sides.

    ``equal_definitions`` is definitional equality, not a proof that the values are equal.
    """
    if isinstance(assume_grain, str):
        raise TypeError("assume_grain must be a sequence of strings")
    return _document(
        _native.metric_diff(
            project_dir,
            left,
            right,
            list(assume_grain),
            *_schema_args(schema, schema_text),
            compiled,
        )
    )


def metric_candidates(
    project_dir: StrPath,
    *,
    select: Sequence[str] = (),
    tags: Sequence[str] = (),
    folders: Sequence[str] = (),
    candidate_threshold: float | None = None,
    split_threshold: float | None = None,
    abbreviations: Mapping[str, str] | None = None,
    compare_within_model: bool = False,
    assume_grain: Sequence[str] = (),
    assets: Sequence[StrPath] = (),
    schema: Schema | None = None,
    schema_text: str | None = None,
    compiled: StrPath | None = None,
) -> dict[str, Any]:
    """Clusters of output columns that are probably the same metric, with each pair's signal breakdown.

    A candidate is not a claim that the values or the definitions are equal. ``abbreviations``
    maps a word to its expansion and is merged over the built-in list. The config file is not read
    here: pass thresholds and abbreviations directly.

    ``assets`` lists Tableau workbook files (``.twb``, ``.twbx``) or folders of them whose calculated
    fields are compared with the warehouse columns; they are read from files, offline. The
    document then also holds ``assets``, ``bi_fields``, ``unparsed`` and ``differences``.
    """
    for name, value in (
        ("select", select),
        ("tags", tags),
        ("folders", folders),
        ("assume_grain", assume_grain),
        ("assets", assets),
    ):
        if isinstance(value, str):
            raise TypeError(f"{name} must be a sequence of strings")
    specs = [f"{word}={expansion}" for word, expansion in (abbreviations or {}).items()]
    return _document(
        _native.metric_candidates(
            project_dir,
            list(select),
            list(tags),
            list(folders),
            candidate_threshold,
            split_threshold,
            specs,
            compare_within_model,
            list(assume_grain),
            [str(path) for path in assets],
            *_schema_args(schema, schema_text),
            compiled,
        )
    )


def metric_proof(
    project_dir: StrPath,
    *,
    left: str,
    right: str,
    assume_grain: Sequence[str] = (),
    top: int | None = None,
    tolerance: str | None = None,
    snapshot: str | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Whether two output columns (``"model.column"``) hold the same metric.

    ``verdict["status"]`` is ``"equivalent"`` (proven under the listed facts and assumptions),
    ``"different"`` (a verified counterexample is in ``counterexample``) or ``"unknown"`` (not
    proven and no counterexample found: this is not "equal"). ``gap_sql`` and the attribution
    queries are read-only SQL for you to run; KumoSQL never runs them. ``tolerance`` is
    ``abs:V``, ``rel:V`` or a number; ``snapshot`` pins both tables to one RFC 3339 timestamp.
    """
    if isinstance(assume_grain, str):
        raise TypeError("assume_grain must be a sequence of strings")
    return _document(
        _native.metric_proof(
            project_dir,
            left,
            right,
            list(assume_grain),
            top,
            tolerance,
            snapshot,
            *_schema_args(schema, schema_text),
        )
    )


def metric_consistency(
    project_dir: StrPath,
    *,
    select: Sequence[str] = (),
    tags: Sequence[str] = (),
    folders: Sequence[str] = (),
    candidate_threshold: float | None = None,
    split_threshold: float | None = None,
    abbreviations: Mapping[str, str] | None = None,
    compare_within_model: bool = False,
    assume_grain: Sequence[str] = (),
    assets: Sequence[StrPath] = (),
    top: int | None = None,
    min_score: float | None = None,
    prove: bool = False,
    max_proofs: int | None = None,
    max_age_days: int | None = None,
    as_of: str | None = None,
    baseline: StrPath | None = None,
    fail_on: Sequence[str] = (),
    data_dir: StrPath | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """The ranked consistency report of the metric clusters (``kumosql metrics consistency``).

    Clusters are ordered by consumer reach x difference severity x candidate confidence, with every
    ranking input shown; each has a suggested canonical member and the diff of every other member
    against it. A crosswalk ``differs`` entry in ``data_dir`` (default: the KumoSQL data folder)
    makes its pair ``acknowledged``; one older than ``max_age_days`` is
    ``stale_acknowledgement`` and no longer suppresses. ``prove`` adds the ``metric_proof``
    verdict per pair (an ``unknown`` stays ``unknown``). ``baseline`` is a previous report
    (a file); the document then has a ``gate``, and with ``fail_on=["new-metric-divergence"]`` a
    tripped gate is ``document["gate"]["tripped"]`` (the command line exits with status 3).
    The config file is not read here.
    """
    for name, value in (
        ("select", select),
        ("tags", tags),
        ("folders", folders),
        ("assume_grain", assume_grain),
        ("assets", assets),
        ("fail_on", fail_on),
    ):
        if isinstance(value, str):
            raise TypeError(f"{name} must be a sequence of strings")
    specs = [f"{word}={expansion}" for word, expansion in (abbreviations or {}).items()]
    status, text = _native.metric_consistency(
        project_dir,
        list(select),
        list(tags),
        list(folders),
        candidate_threshold,
        split_threshold,
        specs,
        compare_within_model,
        list(assume_grain),
        [str(path) for path in assets],
        top,
        min_score,
        prove,
        max_proofs,
        max_age_days,
        as_of,
        baseline,
        list(fail_on),
        data_dir,
        *_schema_args(schema, schema_text),
    )
    if status == 3:
        # A tripped gate still prints the whole document.
        document: dict[str, Any] = json.loads(text)
        return document
    return _document((status, text))


def metric_acknowledge(
    project_dir: StrPath,
    *,
    left: str,
    right: str,
    explanation: str,
    evidence: str | None = None,
    renew: bool = False,
    as_of: str | None = None,
    data_dir: StrPath | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Record an intended difference between two output columns (``"model.column"``).

    Writes a ``differs`` entry, dated ``as_of`` (default today), to ``crosswalk.json`` in
    ``data_dir`` (default: the KumoSQL data folder; refused there unless the process is the
    ``kumosql`` command). ``renew=True`` replaces an earlier acknowledgement of the same pair.
    """
    return _document(
        _native.metric_acknowledge(
            project_dir,
            left,
            right,
            explanation,
            evidence,
            renew,
            as_of,
            data_dir,
            *_schema_args(schema, schema_text),
        )
    )


def duplicate_drift(
    project_dir: StrPath,
    *,
    timeout_seconds: float | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
    compiled: StrPath | None = None,
) -> dict[str, Any]:
    """How the definitions of each table defined by more than one file compare.

    Each group lists every file in load order, the kept file and the rule that picked it, and a class
    (``identical``, ``equivalent`` or ``drifted``); drifted pairs carry a unified diff. A pair the
    prover could not decide is drifted with ``proof`` ``unknown``, never equivalent.
    """
    return _document(
        _native.duplicate_drift(
            project_dir,
            timeout_seconds,
            *_schema_args(schema, schema_text),
            compiled,
        )
    )


def verify(
    base: StrPath,
    head: StrPath,
    keep: Sequence[str] | None = None,
    *,
    keep_file: StrPath | None = None,
    usage: Sequence[StrPath] | None = None,
    protect_schemas: Sequence[str] | None = None,
    protect_names: Sequence[str] | None = None,
    keep_assertions: bool | str = False,
    repo: StrPath | None = None,
    compiled: StrPath | None = None,
    head_compiled: StrPath | None = None,
    timeout_seconds: float | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
    admit: str | None = None,
    data: str | None = None,
    contracts: StrPath | None = None,
    assume_assertions: bool = True,
    stand_ins: Sequence[StrPath] | None = None,
    logical_tables: Sequence[StrPath] | None = None,
) -> dict[str, Any]:
    """Re-prove every kept output of ``head`` against ``base``, one verdict per output.

    Each side is a project folder or a git revision (read read-only from the object store, committed
    files only). ``keep`` takes names, ``"auto"`` and the same ``keep_file``, ``usage``,
    ``protect_schemas`` and ``protect_names`` keep roots as :func:`reduce` (any one is enough).
    Each entry of ``outputs`` has a ``label``: ``proven``, ``proven_with_assumptions``,
    ``unchanged``, ``unknown`` or ``missing``. Nothing is written. ``admit`` is as for
    :func:`reduce`. With ``stand_ins`` (as for :func:`reduce`) and ``data`` in ``admit``, an
    output that does not hold against ``base`` is proved against ``base`` with its stand-in readers
    rewritten, and lists the contract as a data assumption. ``logical_tables`` are files or
    folders of logical table names (semantic source documents with ``source`` and ``table``, or
    mappings of name to table): a contract's ``stand_in`` or ``canonical`` written as such a name
    resolves to that table.

    ``compiled`` is the ``dataform compile --json`` file of ``base`` and ``head_compiled`` that of
    ``head``. With ``head_compiled``, each side that has a graph is compared as its graph compiles
    it; a side without one keeps what its files leave unevaluated unknown.
    """
    if isinstance(keep, str):
        raise TypeError("keep must be a sequence of strings")
    if isinstance(stand_ins, str):
        raise TypeError("stand_ins must be a sequence of paths")
    if isinstance(keep_assertions, str) and keep_assertions not in ("strict", "guarding"):
        raise ValueError('keep_assertions must be a bool, "guarding" or "strict"')
    return _document(
        _native.verify(
            base,
            head,
            None if keep is None else list(keep),
            keep_file,
            None if usage is None else list(usage),
            keep_assertions == "strict",
            repo,
            compiled,
            timeout_seconds,
            *_schema_args(schema, schema_text),
            admit,
            data=data,
            contracts=contracts,
            assume_assertions=bool(assume_assertions),
            stand_ins=None if stand_ins is None else list(stand_ins),
            logical_tables=None if logical_tables is None else list(logical_tables),
            protect_schemas=None if protect_schemas is None else list(protect_schemas),
            protect_names=None if protect_names is None else list(protect_names),
            head_compiled=head_compiled,
        )
    )


def apply_plan(
    project: StrPath,
    plan: Mapping[str, Any] | str,
    *,
    keep: Sequence[str] | None = None,
    keep_file: StrPath | None = None,
    usage: Sequence[StrPath] | None = None,
    protect_schemas: Sequence[str] | None = None,
    protect_names: Sequence[str] | None = None,
    keep_assertions: bool | str = False,
    repo: StrPath | None = None,
    compiled: StrPath | None = None,
    timeout_seconds: float | None = None,
    max_seconds: float | None = None,
    write: bool = False,
    schema: Schema | None = None,
    schema_text: str | None = None,
    admit: str | None = None,
    stand_ins: Sequence[StrPath] | None = None,
    data: str | None = None,
    contracts: StrPath | None = None,
    assume_assertions: bool = True,
    logical_tables: Sequence[StrPath] | None = None,
) -> dict[str, Any]:
    """Apply a plan of steps (``reduce``, ``extract_shared_model``, ``edit``, ``apply_cube_plan``,
    ``replace_stand_in``) in memory and prove the final state against the original, one final
    verdict per kept output.

    ``plan`` is a ``kumosql/plan/v1`` document (a ``dict`` or JSON text; see ``kumosql schema
    apply-plan``, ``.plan``). The verdicts of the steps are information only. Nothing is written
    unless ``write`` is true, and then only when every kept output is proved. ``admit`` is as for
    :func:`reduce` and applies to the reduce steps and the final proof; ``replace_stand_in`` steps
    apply only with ``"data"``. ``stand_ins`` are ``kumosql/stand-in/v1`` contract files, equivalence
    files or folders (as for :func:`reduce`) every ``replace_stand_in`` and reduce step reads; the final proof rests
    on the ones the plan applied, and ``stand_in_rewrites`` and ``stand_in_checks`` list what moved
    and what was refused. ``max_seconds`` is one wall-clock deadline for the whole run (every step
    and every proof): steps it leaves no time for are skipped (``status: "skipped"``, listed in
    ``skipped_steps``), the result has ``budget_exhausted: True``, and ``write`` then writes nothing.
    ``logical_tables`` are as for :func:`verify`; give the ones the plan was made with.
    """
    if isinstance(keep, str):
        raise TypeError("keep must be a sequence of strings")
    if isinstance(stand_ins, str):
        raise TypeError("stand_ins must be a sequence of paths")
    if isinstance(keep_assertions, str) and keep_assertions not in ("strict", "guarding"):
        raise ValueError('keep_assertions must be a bool, "guarding" or "strict"')
    text = plan if isinstance(plan, str) else json.dumps(plan)
    return _document(
        _native.apply_plan(
            project,
            text,
            None if keep is None else list(keep),
            keep_file,
            None if usage is None else list(usage),
            keep_assertions == "strict",
            repo,
            compiled,
            timeout_seconds,
            max_seconds,
            bool(write),
            *_schema_args(schema, schema_text),
            admit,
            None if stand_ins is None else list(stand_ins),
            data=data,
            contracts=contracts,
            assume_assertions=bool(assume_assertions),
            logical_tables=None if logical_tables is None else list(logical_tables),
            protect_schemas=None if protect_schemas is None else list(protect_schemas),
            protect_names=None if protect_names is None else list(protect_names),
        )
    )


def plan_refactor(
    project: StrPath,
    keep: Sequence[str] | None = None,
    *,
    keep_file: StrPath | None = None,
    usage: Sequence[StrPath] | None = None,
    protect_schemas: Sequence[str] | None = None,
    protect_names: Sequence[str] | None = None,
    keep_assertions: bool | str = False,
    repo: StrPath | None = None,
    compiled: StrPath | None = None,
    timeout_seconds: float | None = None,
    max_seconds: float | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
    admit: str | None = None,
    stand_ins: Sequence[StrPath] | None = None,
    cube_request: StrPath | None = None,
    existing_schemas: Sequence[str] | None = None,
    existing_names: Sequence[str] | None = None,
    existing_tags: Sequence[str] | None = None,
    conventions: StrPath | None = None,
    schedules: Mapping[str, str] | None = None,
    logical_tables: Sequence[StrPath] | None = None,
    suggest_tests: bool = False,
    suggest_tests_top: int | None = None,
) -> dict[str, Any]:
    """Plan an architectural refactoring as a ``kumosql/plan/v1`` plan (dry run; never writes).

    Four stages are tried in order on the project in memory: stand-in replacement under the
    ``stand_ins`` contracts (only with ``admit`` including ``"data"``), shared cubes over the
    aggregate models (or ``cube_request``), shared models for repeated ``WITH`` tables, and a sweep of
    every model no kept output or ``usage`` table needs. A stage is kept only when the state it leaves
    still proves every kept output and usage reader against the original. ``.plan`` can be passed to
    :func:`apply_plan` (with the same ``usage``) and gives the same final state and verdicts.
    ``max_seconds`` is one wall-clock deadline for the whole run (every stage, every proof and the
    final run): stages it leaves no time for are listed in ``skipped_stages``, a stage it cuts short
    has ``reason: "budget_exhausted"``, and the partial plan has ``budget_exhausted: True``.
    ``logical_tables`` are as for :func:`verify`: a contract written against semantic source names
    (``canonical: dim_store``) resolves to the tables they name.
    When ``suggest_tests=True``, ``suggested_tests`` ranks read-only checks that would unlock more
    refactors of the original project in the time the stages leave (at most ``suggest_tests_top``,
    default 10).
    """
    if isinstance(keep, str):
        raise TypeError("keep must be a sequence of strings")
    if isinstance(keep_assertions, str) and keep_assertions not in ("strict", "guarding"):
        raise ValueError('keep_assertions must be a bool, "guarding" or "strict"')
    return _document(
        _native.plan_refactor(
            project,
            None if keep is None else list(keep),
            keep_file,
            None if usage is None else list(usage),
            keep_assertions == "strict",
            repo,
            compiled,
            timeout_seconds,
            max_seconds,
            *_schema_args(schema, schema_text),
            admit,
            None if stand_ins is None else list(stand_ins),
            cube_request,
            None if existing_schemas is None else list(existing_schemas),
            None if existing_names is None else list(existing_names),
            None if existing_tags is None else list(existing_tags),
            conventions,
            None if schedules is None else dict(schedules),
            logical_tables=None if logical_tables is None else list(logical_tables),
            suggest_tests=suggest_tests,
            suggest_tests_top=suggest_tests_top,
            protect_schemas=None if protect_schemas is None else list(protect_schemas),
            protect_names=None if protect_names is None else list(protect_names),
        )
    )


def suggest_tests(
    project: StrPath,
    *,
    schema: Schema | None = None,
    schema_text: str | None = None,
    repo: StrPath | None = None,
    compiled: StrPath | None = None,
    usage: Sequence[StrPath] | None = None,
    stats: Sequence[StrPath] | None = None,
    dry_run_bytes: StrPath | None = None,
    slot_ms_per_gb: float | None = None,
    usd_per_tb: float | None = None,
    usd_per_slot_hour: float | None = None,
    stand_ins: Sequence[StrPath] | None = None,
    request: StrPath | None = None,
    top: int | None = None,
    kinds: Sequence[str] | None = None,
    min_confidence: float | None = None,
    discover_stand_ins: bool | None = None,
    max_seconds: float | None = None,
    timeout_seconds: float | None = None,
    min_nodes: int | None = None,
    collectors: Sequence[str] | None = None,
) -> dict[str, Any]:
    """Rank read-only BigQuery checks by how many refactors they would unlock.

    Discovers root and thin-wrapper stand-in hypotheses, model-level overlap hypotheses
    (``model_overlap_candidate`` via the ``model_overlap`` collector), and deduplicated blocking
    premises. Returns a ``kumosql/suggest-tests/v1`` document. Strictly offline: generates SQL and
    draft contracts, never runs a query, never writes a file, and never admits a hypothesis into a
    proof.
    """
    return _document(
        _native.suggest_tests(
            project,
            *_schema_args(schema, schema_text),
            repo,
            compiled,
            None if usage is None else list(usage),
            None if stats is None else list(stats),
            dry_run_bytes,
            slot_ms_per_gb,
            usd_per_tb,
            usd_per_slot_hour,
            None if stand_ins is None else list(stand_ins),
            request,
            top,
            None if kinds is None else list(kinds),
            min_confidence,
            discover_stand_ins,
            max_seconds,
            timeout_seconds,
            min_nodes,
            None if collectors is None else list(collectors),
        )
    )


def shared_core(
    project: StrPath,
    *,
    schema: Schema | None = None,
    schema_text: str | None = None,
    repo: StrPath | None = None,
    compiled: StrPath | None = None,
    stand_ins: Sequence[StrPath] | None = None,
    top: int | None = None,
    min_models: int | None = None,
    discover_stand_ins: bool | None = None,
    max_seconds: float | None = None,
    timeout_seconds: float | None = None,
) -> dict[str, Any]:
    """Find models that repeat one core of joins and derived columns, and the base they could share.

    Returns a ``kumosql/shared-core/v1`` document: ``clusters`` actionable ones first and then by
    repeated logic removed, each with the proposed base, what every consumer keeps (filters, date ranges, grain and extra
    columns are residuals, never blockers), a rewrite, and a check that compares the rewrite with
    that model's own old query. Every cluster is an unverified hypothesis. Strictly offline: never
    runs a query and never writes a file.
    """
    return _document(
        _native.shared_core(
            project,
            *_schema_args(schema, schema_text),
            repo,
            compiled,
            None if stand_ins is None else list(stand_ins),
            top,
            min_models,
            discover_stand_ins,
            max_seconds,
            timeout_seconds,
        )
    )


def report_map(
    project: StrPath,
    report: str,
    models: StrPath | None = None,
    *,
    schema: Schema | None = None,
    schema_text: str | None = None,
    compiled: StrPath | None = None,
    top: int | None = None,
    config: StrPath | None = None,
) -> dict[str, Any]:
    """Map a SQL report model's columns onto the Malloy models in the folder ``models``
    (``kumosql report-map``).

    Returns a ``kumosql/report-map/v1`` document: per column a label (``proven``, ``likely`` or
    ``no_measure_yet``), ranked candidate fields and the check that settles each column that is not
    proven; a ``draft`` ``.malloy`` file with the result of compiling it; a ``reconciliation``
    query comparing the report with the draft (``sql`` is ``None`` with the missing input when it
    cannot be written); and ``next_steps``. ``proven`` is about definitions, not data.

    ``config`` is the path of a ``kumosql.yaml`` file (no file is discovered): without
    ``models`` its ``semantic.models`` is read, and its Malloy ignore globs leave files out.
    Strictly offline: never runs a query and never writes a file.
    """
    return _document(
        _native.report_map(
            project,
            report,
            models,
            *_schema_args(schema, schema_text),
            compiled,
            top,
            config,
        )
    )


def job_lineage_compare(
    project_dir: StrPath,
    job_lineage: StrPath | Sequence[StrPath],
    *,
    mapping: Mapping[str, str] | None = None,
    window_start: str | None = None,
    window_end: str | None = None,
    examples: int | None = None,
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Compare a staged table of what jobs read with the project's lineage, in both directions.

    ``job_lineage`` is one export file or several (CSV or JSON lines). ``mapping`` names the export
    column of each field (``job_id``, ``table``, ``column``, ``user``, ``time``, ``destination``).
    ``window_start`` (inclusive) and ``window_end`` (exclusive) are dates or timestamps. The result
    lists reads no model of the project explains and project edges no job exercised, with counts
    and at most ``examples`` examples each. User names are never returned.
    """
    files = (
        [job_lineage]
        if isinstance(job_lineage, (str, os.PathLike))
        else list(job_lineage)
    )
    pairs = [f"{field}={column}" for field, column in (mapping or {}).items()]
    return _document(
        _native.job_lineage_compare(
            project_dir,
            files,
            pairs,
            window_start,
            window_end,
            examples,
            *_schema_args(schema, schema_text),
        )
    )



def usage(files: Sequence[StrPath]) -> dict[str, Any]:
    """Read usage exports of the readers outside the project (BI workbooks, scheduled jobs,
    warehouse readers) and return them as one ``kumosql/usage/v1`` document."""
    return _document(_native.usage([os.fspath(f) for f in files]))


def repeated_work(
    project_dir: StrPath,
    *,
    min_nodes: int = 12,
    similarity: float = 0.7,
    min_readers: int = 3,
    schema: Schema | None = None,
    schema_text: str | None = None,
    compiled: StrPath | None = None,
) -> dict[str, Any]:
    """Find repeated logic and repeated table scans across a Dataform project."""
    return _document(
        _native.repeated_work(
            project_dir,
            min_nodes,
            similarity,
            min_readers,
            *_schema_args(schema, schema_text),
            compiled,
        )
    )


def infer_schema(
    project_dir: StrPath,
    *,
    schema: Schema | None = None,
    schema_text: str | None = None,
) -> dict[str, Any]:
    """Derive the columns of undeclared source tables from how a project reads them.

    Each list is labeled ``inferred_from_usage`` with a confidence, is never complete, and comes
    with a read-only SQL check that the columns exist. Tables ``schema`` already lists are not
    inferred.
    """
    return _document(
        _native.infer_schema(project_dir, *_schema_args(schema, schema_text))
    )


def capabilities() -> dict[str, Any]:
    """List the commands, output schemas, input formats and optional features of this build."""
    return _document(_native.capabilities())
