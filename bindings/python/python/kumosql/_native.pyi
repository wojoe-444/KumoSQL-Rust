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
def catalog_import(paths: list[_Path]) -> tuple[int, str]: ...
def change_report(
    base: _Path,
    head: _Path,
    schema: _Path | None = None,
    schema_text: str | None = None,
    base_compiled: _Path | None = None,
    head_compiled: _Path | None = None,
    repo: _Path | None = None,
    stats: list[_Path] | None = None,
    dry_run_bytes: _Path | None = None,
    slot_ms_per_gb: float | None = None,
    usd_per_tb: float | None = None,
    usd_per_slot_hour: float | None = None,
    usage: list[_Path] | None = None,
) -> tuple[int, str]: ...
def mcp_tools() -> tuple[int, str]: ...
def mcp_call(
    project_dir: _Path,
    tool: str,
    arguments: str,
    schema: _Path | None = None,
    schema_text: str | None = None,
    config: _Path | None = None,
) -> tuple[int, str]: ...

def actions(
    project_dir: _Path,
    schema: _Path | None = None,
    schema_text: str | None = None,
    compiled: _Path | None = None,
) -> tuple[int, str]: ...
def compiled_lineage(
    compiled_graph: _Path,
    jobs: _Path | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def malloy(
    models_dir: _Path | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
    config: _Path | None = None,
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
    schema_text: str | None = None, compiled: _Path | None = None,
) -> tuple[int, str]: ...
def untangle(
    project_dir: _Path,
    compare: _Path | None = None,
    usage: _Path | None = None,
    generated_tags: list[str] | None = None,
    generated_paths: list[str] | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
    compiled: _Path | None = None,
    compare_compiled: _Path | None = None,
    repo: _Path | None = None,
    group_by: list[str] | None = None,
    top: int | None = None,
    min_nodes: int | None = None,
    kinds: list[str] | None = None,
    suppressions: _Path | None = None,
    today: str | None = None,
    tag_groups: dict[str, list[str]] | None = None,
    score_weights: dict[str, float] | None = None,
    stats: list[_Path] | None = None,
    dry_run_bytes: _Path | None = None,
    slot_ms_per_gb: float | None = None,
    usd_per_tb: float | None = None,
    usd_per_slot_hour: float | None = None,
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
def rewrite(
    sql: str,
    rules: list[str],
    schema: _Path | None = None,
    schema_text: str | None = None,
    facts_path: _Path | None = None,
    facts_json: str | None = None,
    contracts: _Path | None = None,
) -> tuple[int, str]: ...
def facts(
    project_dir: _Path, schema: _Path | None = None, schema_text: str | None = None
) -> tuple[int, str]: ...
def assertions(
    project_dir: _Path,
    documented_keys: list[str] | None = None,
    contracts: _Path | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def checks(
    contracts: _Path, schema: _Path | None = None, schema_text: str | None = None
) -> tuple[int, str]: ...
def replay(
    record: _Path,
    contracts: _Path | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def business_checks(request: _Path) -> tuple[int, str]: ...
def business_checks_json(json: str) -> tuple[int, str]: ...
def cube_plan(
    request: _Path,
    contracts: _Path | None = None,
    policy: str | None = None,
    stats: list[_Path] | None = None,
    dry_run_bytes: _Path | None = None,
    slot_ms_per_gb: float | None = None,
    usd_per_tb: float | None = None,
    usd_per_slot_hour: float | None = None,
) -> tuple[int, str]: ...
def cube_plan_outputs(
    outputs: list[_Path] | None = None,
    model: _Path | None = None,
    request: _Path | None = None,
    contracts: _Path | None = None,
    policy: str | None = None,
    schema: _Path | None = None,
    config: _Path | None = None,
    stats: list[_Path] | None = None,
    dry_run_bytes: _Path | None = None,
    slot_ms_per_gb: float | None = None,
    usd_per_tb: float | None = None,
    usd_per_slot_hour: float | None = None,
) -> tuple[int, str]: ...
def cube_plan_json(
    json: str,
    contracts: _Path | None = None,
    policy: str | None = None,
    stats: list[_Path] | None = None,
    dry_run_bytes: _Path | None = None,
    slot_ms_per_gb: float | None = None,
    usd_per_tb: float | None = None,
    usd_per_slot_hour: float | None = None,
) -> tuple[int, str]: ...
def prove(
    left: str,
    right: str,
    same_tie_breaking: bool,
    contracts: _Path | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
    admit: str | None = None,
    data: str | None = None,
    as_of: str | None = None,
    record: _Path | None = None,
    assume_assertions: bool = False,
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
    congruence: bool = False,
    shared_choice: bool = False,
    admit: str | None = None,
    data: str | None = None,
    as_of: str | None = None,
    reconcile_key: list[str] = ...,
    float_tolerance: str | None = None,
    known_differences: _Path | None = None,
    old_model: str | None = None,
    new_model: str | None = None,
    model: str | None = None,
    replaces: str | None = None,
    project: _Path | None = None,
    base: _Path | None = None,
    head: _Path | None = None,
    repo: _Path | None = None,
    compiled: _Path | None = None,
    inline_left: list[str] = ...,
    inline_right: list[str] = ...,
) -> tuple[int, str]: ...
def check(sql: str) -> tuple[int, str]: ...
def lineage(sql: str) -> tuple[int, str]: ...
def query_containment(
    narrow: str, broad: str, set: bool, same_tie_breaking: bool
) -> tuple[int, str]: ...
def to_sqlx(
    path: _Path | None = None,
    sql: str | None = None,
    project: _Path | None = None,
    conventions: _Path | None = None,
    documented_keys: list[_Path] | None = None,
) -> tuple[int, str]: ...
def sql_complexity(sql: str) -> tuple[int, str]: ...
def sql_validate(sql: str, max_chars: int | None = None) -> tuple[int, str]: ...
def sql_script(sql: str, tables: bool = False) -> tuple[int, str]: ...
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
    data: str | None = None,
    assume_assertions: bool = False,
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
    format: str = "json",
    chains: str = "inline",
    compact: bool = False,
    detail_job_ids: int | None = None,
) -> tuple[int, str]: ...
def json_schema(command: str) -> tuple[int, str]: ...
def command_names() -> list[str]: ...

MAX_PARITY_INPUT_BYTES: int

def table_profile(
    project_dir: _Path | None = None,
    sql: str | None = None,
    assume_grain: list[str] = ...,
    role_declared: list[str] = ...,
    schema: _Path | None = None,
    schema_text: str | None = None,
    compiled: _Path | None = None,
) -> tuple[int, str]: ...
def duplicates(
    project_dir: _Path,
    min_nodes: int = 12,
    threshold: float = 0.7,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def overlap(
    project_dir: _Path,
    model: str | None = None,
    sql: str | None = None,
    assume_grain: list[str] = ...,
    min_coverage: float | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
    compiled: _Path | None = None,
) -> tuple[int, str]: ...
def rollups(
    project_dir: _Path,
    model: str | None = None,
    sql: str | None = None,
    mappings: list[str] = ...,
    assume_grain: list[str] = ...,
    min_coverage: float | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
    compiled: _Path | None = None,
) -> tuple[int, str]: ...
def model_reuse(
    query: str,
    model: str,
    model_name: str = "mv0",
    identity: bool = False,
    unique_keys: dict[str, list[list[str]]] = ...,
    not_null: dict[str, list[str]] = ...,
    schema: _Path | None = None,
    schema_text: str | None = None,
    admit: str | None = None,
    data: str | None = None,
    contracts: _Path | None = None,
    assume_assertions: bool = True,
) -> tuple[int, str]: ...
def view_candidates(
    project_dir: _Path | None = None,
    workload: _Path | None = None,
    workload_json: str | None = None,
    min_support: int = 2,
    max_tables: int = 4,
    budget: int | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
    compiled: _Path | None = None,
) -> tuple[int, str]: ...
def reconcile_sql(
    left: str,
    right: str,
    keys: list[str],
    ignore: list[str] = ...,
    include_samples: bool = False,
    sample_limit: int = 5,
    standalone: bool = False,
    float_tolerance: float = 1e-12,
    float_relative: float = 1e-9,
    tolerance: str | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
    as_of: str | None = None,
    known_differences: _Path | None = None,
    old_model: str | None = None,
    new_model: str | None = None,
) -> tuple[int, str]: ...
def fingerprint_sql(
    project_dir: _Path | None = None,
    before: str | None = None,
    after: str | None = None,
    before_dataset: str | None = None,
    after_dataset: str | None = None,
    columns: list[str] = ...,
    label: str | None = None,
    where_clause: str | None = None,
    normalize: dict[str, str] = ...,
    keys: list[str] = ...,
    limit: int | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def key_check_sql(
    table: str,
    keys: list[str],
    join: str | None = None,
    on: list[str] = ...,
    split: str | None = None,
    include_samples: bool = False,
    top: int = 5,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def join_order(
    sql: str,
    stats: _Path | None = None,
    stats_json: str | None = None,
    model: str = "cout",
    greedy: bool = False,
) -> tuple[int, str]: ...
def incremental(
    project_dir: _Path | None = None,
    sqlx: str | None = None,
    seeds: int = 20,
    batches: int = 4,
    seed: int = 0,
    change_kinds: list[str] = ...,
    schema: _Path | None = None,
    schema_text: str | None = None,
    compiled: _Path | None = None,
) -> tuple[int, str]: ...
def ci_check(
    base: _Path,
    head: _Path,
    fail_on_unproven: bool = False,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def consolidate(
    project_dir: _Path,
    tables: list[str],
    target: str,
    stable_selection: bool = False,
    timeout_seconds: float | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
    include_generated: bool = False,
    compiled: _Path | None = None,
    admit: str | None = None,
    data: str | None = None,
    contracts: _Path | None = None,
    assume_assertions: bool = True,
    migrate_assertions: bool = False,
    usage: list[_Path] = ...,
    allow_delete: list[str] = ...,
) -> tuple[int, str]: ...
def shared_models(
    project_dir: _Path,
    group_id: str | None = None,
    name: str | None = None,
    kind: str | None = None,
    min_nodes: int = 12,
    conventions: _Path | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
    compiled: _Path | None = None,
    tiers: bool = False,
    near_duplicates: bool = False,
) -> tuple[int, str]: ...
def minimize(
    protect: list[str],
    tables: _Path | None = None,
    tables_json: str | None = None,
    factor: bool = False,
    lower_score_only: bool = False,
    max_seconds: float | None = None,
    max_steps: int | None = None,
    timeout_seconds: float | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
    work_budget: int | None = None,
    proof_cache: _Path | None = None,
    max_sql_bytes: int | None = None,
    compiled: _Path | None = None,
    admit: str | None = None,
) -> tuple[int, str]: ...
def reduce(
    project_dir: _Path,
    keep: list[str] | None = None,
    keep_assertions: bool = False,
    strict: bool = False,
    no_rewrite: bool = False,
    no_factor: bool = False,
    new_table_type: str = "view",
    max_seconds: float | None = None,
    timeout_seconds: float | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
    compiled: _Path | None = None,
    include_generated: bool = False,
    keep_file: _Path | None = None,
    usage: list[_Path] | None = None,
    allow_delete: list[str] | None = None,
    protect_schemas: list[str] | None = None,
    protect_names: list[str] | None = None,
    preview: bool = False,
    strict_assertions: bool = False,
    exclude_moves: list[str] | None = None,
    pin: list[str] | None = None,
    work_budget: int | None = None,
    max_attempts: int | None = None,
    resume: _Path | None = None,
    proof_cache: _Path | None = None,
    max_sql_bytes: int | None = None,
    admit: str | None = None,
    migrate_assertions: bool = False,
    data: str | None = None,
    contracts: _Path | None = None,
    assume_assertions: bool = True,
    stand_ins: list[_Path] | None = None,
) -> tuple[int, str]: ...
def capabilities() -> tuple[int, str]: ...
def infer_schema(
    project_dir: _Path,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def usage(files: list[_Path]) -> tuple[int, str]: ...
def repeated_work(
    project_dir: _Path,
    min_nodes: int = 12,
    similarity: float = 0.7,
    min_readers: int = 3,
    schema: _Path | None = None,
    schema_text: str | None = None,
    compiled: _Path | None = None,
) -> tuple[int, str]: ...
def advisor(
    project_dir: _Path,
    jobs: _Path | None = None,
    sizes: _Path | None = None,
    refresh_per_day: float | None = None,
    days: float | None = None,
    budget_bytes: float | None = None,
    limit: int | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
    compiled: _Path | None = None,
) -> tuple[int, str]: ...
def metric_definition(
    project_dir: _Path,
    model: str | None = None,
    column: str | None = None,
    assume_grain: list[str] = ...,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def metric_candidates(
    project_dir: _Path,
    select: list[str] = ...,
    tags: list[str] = ...,
    folders: list[str] = ...,
    candidate_threshold: float | None = None,
    split_threshold: float | None = None,
    abbreviations: list[str] = ...,
    compare_within_model: bool = False,
    assume_grain: list[str] = ...,
    assets: list[_Path] = ...,
    schema: _Path | None = None,
    schema_text: str | None = None,
    compiled: _Path | None = None,
) -> tuple[int, str]: ...
def metric_proof(
    project_dir: _Path,
    left: str,
    right: str,
    assume_grain: list[str] = ...,
    top: int | None = None,
    tolerance: str | None = None,
    snapshot: str | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def metric_consistency(
    project_dir: _Path,
    select: list[str] = ...,
    tags: list[str] = ...,
    folders: list[str] = ...,
    candidate_threshold: float | None = None,
    split_threshold: float | None = None,
    abbreviations: list[str] = ...,
    compare_within_model: bool = False,
    assume_grain: list[str] = ...,
    assets: list[_Path] = ...,
    top: int | None = None,
    min_score: float | None = None,
    prove: bool = False,
    max_proofs: int | None = None,
    max_age_days: int | None = None,
    as_of: str | None = None,
    baseline: _Path | None = None,
    fail_on: list[str] = ...,
    data_dir: _Path | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def metric_acknowledge(
    project_dir: _Path,
    left: str,
    right: str,
    explanation: str,
    evidence: str | None = None,
    renew: bool = False,
    as_of: str | None = None,
    data_dir: _Path | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def metric_diff(
    project_dir: _Path,
    left: str,
    right: str,
    assume_grain: list[str] = ...,
    schema: _Path | None = None,
    schema_text: str | None = None,
    compiled: _Path | None = None,
) -> tuple[int, str]: ...
def duplicate_drift(
    project_dir: _Path,
    timeout_seconds: float | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
    compiled: _Path | None = None,
) -> tuple[int, str]: ...
def report_map(
    project: _Path,
    report: str,
    models: _Path | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
    compiled: _Path | None = None,
    top: int | None = None,
    config: _Path | None = None,
) -> tuple[int, str]: ...
def shared_core(
    project: _Path,
    schema: _Path | None = None,
    schema_text: str | None = None,
    repo: _Path | None = None,
    compiled: _Path | None = None,
    stand_ins: list[_Path] | None = None,
    top: int | None = None,
    min_models: int | None = None,
    discover_stand_ins: bool | None = None,
    max_seconds: float | None = None,
    timeout_seconds: float | None = None,
) -> tuple[int, str]: ...
def job_lineage_compare(
    project_dir: _Path,
    job_lineage: list[_Path],
    mapping: list[str] = ...,
    window_start: str | None = None,
    window_end: str | None = None,
    examples: int | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
) -> tuple[int, str]: ...
def verify(
    base: _Path,
    head: _Path,
    keep: list[str] | None = None,
    keep_file: _Path | None = None,
    usage: list[_Path] | None = None,
    strict_assertions: bool = False,
    repo: _Path | None = None,
    compiled: _Path | None = None,
    timeout_seconds: float | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
    admit: str | None = None,
    data: str | None = None,
    contracts: _Path | None = None,
    assume_assertions: bool = True,
    stand_ins: list[_Path] | None = None,
    logical_tables: list[_Path] | None = None,
    protect_schemas: list[str] | None = None,
    protect_names: list[str] | None = None,
    head_compiled: _Path | None = None,
) -> tuple[int, str]: ...
def apply_plan(
    project: _Path,
    plan: str,
    keep: list[str] | None = None,
    keep_file: _Path | None = None,
    usage: list[_Path] | None = None,
    strict_assertions: bool = False,
    repo: _Path | None = None,
    compiled: _Path | None = None,
    timeout_seconds: float | None = None,
    max_seconds: float | None = None,
    write: bool = False,
    schema: _Path | None = None,
    schema_text: str | None = None,
    admit: str | None = None,
    stand_ins: list[_Path] | None = None,
    data: str | None = None,
    contracts: _Path | None = None,
    assume_assertions: bool = True,
    logical_tables: list[_Path] | None = None,
    protect_schemas: list[str] | None = None,
    protect_names: list[str] | None = None,
) -> tuple[int, str]: ...
def plan_refactor(
    project: _Path,
    keep: list[str] | None = None,
    keep_file: _Path | None = None,
    usage: list[_Path] | None = None,
    strict_assertions: bool = False,
    repo: _Path | None = None,
    compiled: _Path | None = None,
    timeout_seconds: float | None = None,
    max_seconds: float | None = None,
    schema: _Path | None = None,
    schema_text: str | None = None,
    admit: str | None = None,
    stand_ins: list[_Path] | None = None,
    cube_request: _Path | None = None,
    existing_schemas: list[str] | None = None,
    existing_names: list[str] | None = None,
    existing_tags: list[str] | None = None,
    conventions: _Path | None = None,
    schedules: dict[str, str] | None = None,
    logical_tables: list[_Path] | None = None,
    suggest_tests: bool = False,
    suggest_tests_top: int | None = None,
    protect_schemas: list[str] | None = None,
    protect_names: list[str] | None = None,
) -> tuple[int, str]: ...
def suggest_tests(
    project: _Path,
    schema: _Path | None = None,
    schema_text: str | None = None,
    repo: _Path | None = None,
    compiled: _Path | None = None,
    usage: list[_Path] | None = None,
    stats: list[_Path] | None = None,
    dry_run_bytes: _Path | None = None,
    slot_ms_per_gb: float | None = None,
    usd_per_tb: float | None = None,
    usd_per_slot_hour: float | None = None,
    stand_ins: list[_Path] | None = None,
    request: _Path | None = None,
    top: int | None = None,
    kinds: list[str] | None = None,
    min_confidence: float | None = None,
    discover_stand_ins: bool | None = None,
    max_seconds: float | None = None,
    timeout_seconds: float | None = None,
    min_nodes: int | None = None,
    collectors: list[str] | None = None,
) -> tuple[int, str]: ...
