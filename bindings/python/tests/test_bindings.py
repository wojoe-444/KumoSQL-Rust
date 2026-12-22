"""Tests for the kumosql Python package.

Each function's dict must equal the document the ``kumosql`` binary prints for the same input:
the same keys in the same order and the same values. The binary is taken from ``KUMOSQL_BIN``,
else from the repository's ``target/debug`` or ``target/release`` folder (build it with
``cargo build -p kumosql-cli``). Without a binary of the same version, the comparisons are
skipped, unless ``KUMOSQL_REQUIRE_BIN=1`` (as in CI) turns that into a failure.
"""

from __future__ import annotations

import concurrent.futures
import importlib.metadata
import json
import os
import pickle
import re
import shutil
import subprocess
import zipfile
from pathlib import Path
from typing import Any, Callable

import kumosql
import pytest

BINDINGS = Path(__file__).resolve().parents[1]
REPO = BINDINGS.parents[1]
FIXTURES = REPO / "crates" / "kumosql-cli" / "tests" / "fixtures"

DATAFORM = FIXTURES / "dataform"
GRAPH = FIXTURES / "lineage" / "graph.json"
HISTORY = GRAPH.with_name("history.json")
BAD_JOBS = GRAPH.with_name("invalid-jobs.json")
MALLOY = FIXTURES / "malloy"
SCHEMA = FIXTURES / "schema.json"
BAD_SCHEMA = FIXTURES / "bad_schema.json"
PROFILES = FIXTURES / "profiles.json"
RUNS = FIXTURES / "serve" / "runs.malloy"
WORKBOOK = FIXTURES / "to_sqlx" / "workbook.sql"
LOCAL = FIXTURES / "local"
OPENMETADATA = FIXTURES / "openmetadata"
PROOFS = FIXTURES / "proofs"
GROUPED = (PROOFS / "grouped.sql").read_text(encoding="utf-8").strip()
REPRESENTATIVE = (PROOFS / "representative.sql").read_text(encoding="utf-8").strip()
PARITY = FIXTURES / "parity_analysis"
METRICS = FIXTURES / "metrics"
METRIC_DIFF = FIXTURES / "metric_diff"
METRIC_CANDIDATES = FIXTURES / "metric_candidates"
METRIC_PROOF = FIXTURES / "metric_proof"
DUPLICATE_DRIFT = FIXTURES / "duplicate_drift"
JOB_LINEAGE = FIXTURES / "job_lineage"
PARITY_PROJECT = PARITY / "project"
PARITY_SCHEMA = PARITY / "schema.json"
REPORT_MAP = REPO / "crates" / "kumosql-analysis" / "tests" / "fixtures" / "report_map"
PARITY_KNOWN = PARITY / "known_differences.yaml"
PARITY_WORKLOAD = PARITY / "workload.json"
PARITY_STATS = PARITY / "stats.json"
PARITY_TABLES = PARITY / "tables.json"
PARITY_SIZES = PARITY / "sizes.json"
PARITY_JOBS = PARITY / "jobs.json"
INC_PROJECT = FIXTURES / "incremental" / "head"
EXAMPLES = REPO / "docs" / "examples"
OUTPUT_SPEC = EXAMPLES / "cube-plan-output-spec.yaml"
CUBE_MODEL = EXAMPLES / "cube-plan-model"
FLAT_SPEC = EXAMPLES / "cube-plan-flat" / "output_specs" / "sales_summary.yaml"
FLAT_MODEL = EXAMPLES / "cube-plan-flat" / "models"
VOLATILE = (PROOFS / "volatile.sql").read_text(encoding="utf-8").strip()
FD = PROOFS / "fd.json"
BUSINESS = REPO / "docs" / "examples" / "business-checks-request.json"


# ---------------------------------------------------------------------------- the binary


def _find_binary() -> Path | None:
    configured = os.environ.get("KUMOSQL_BIN")
    if configured:
        return Path(configured)
    exe = "kumosql.exe" if os.name == "nt" else "kumosql"
    for profile in ("debug", "release"):
        candidate = REPO / "target" / profile / exe
        if candidate.is_file():
            return candidate
    return None


def _binary_or_reason() -> tuple[Path | None, str]:
    binary = _find_binary()
    if binary is None or not binary.is_file():
        return None, "the kumosql binary is not built (cargo build -p kumosql-cli)"
    version = subprocess.run(
        [str(binary), "--version"], capture_output=True, text=True, check=False
    ).stdout.strip()
    if version != f"kumosql {kumosql.__version__}":
        return None, f"the kumosql binary is {version!r}, not version {kumosql.__version__}"
    return binary, ""


@pytest.fixture(scope="session")
def kumosql_bin() -> Path:
    binary, reason = _binary_or_reason()
    if binary is None:
        if os.environ.get("KUMOSQL_REQUIRE_BIN") == "1":
            pytest.fail(reason)
        pytest.skip(reason)
    return binary


def run_cli(binary: Path, args: list[Any]) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(
        [str(binary), *[str(a) for a in args]], capture_output=True, cwd=REPO, check=False
    )


def ordered(value: Any) -> Any:
    """``value`` with each dict turned into its list of (key, value) pairs, so that comparing two
    results also compares key order."""
    if isinstance(value, dict):
        return [(key, ordered(item)) for key, item in value.items()]
    if isinstance(value, list):
        return [ordered(item) for item in value]
    return value


# Keys whose values describe the run or the build rather than the result: the wall-clock time a
# command took, and the git commit the extension or binary was built from (a wheel built in a
# packaging container records none). Their presence and position are still compared.
VOLATILE_KEYS = frozenset({"seconds", "kumosql_commit"})


def without_volatile(value: Any) -> Any:
    """``value`` with the values of :data:`VOLATILE_KEYS` replaced by a placeholder."""
    if isinstance(value, dict):
        return {
            key: "<volatile>" if key in VOLATILE_KEYS else without_volatile(item)
            for key, item in value.items()
        }
    if isinstance(value, list):
        return [without_volatile(item) for item in value]
    return value


def assert_same_document(actual: dict[str, Any], stdout: bytes) -> None:
    expected = without_volatile(json.loads(stdout.decode("utf-8")))
    actual = without_volatile(actual)
    assert actual == expected
    assert ordered(actual) == ordered(expected)


# ---------------------------------------------------------------------------- parity cases

Call = Callable[[], dict[str, Any]]

MODEL = 'config { type: "view" }\nselect id from ${ref("items")} where 1 = 1 and id > 2'
TIED = "SELECT id, ROW_NUMBER() OVER (ORDER BY score) AS rn FROM items"
TIED_RECASED = "select id, row_number() over (order by score) as rn from items"

CASES: list[tuple[str, Call, list[Any]]] = [
    (
        "fix",
        lambda: kumosql.fix_sql("SELECT * FROM orders", ["AM04"], schema=SCHEMA),
        ["fix", "SELECT * FROM orders", "--rule", "AM04", "--schema", SCHEMA],
    ),
    ("format", lambda: kumosql.format_sql(MODEL), ["format", MODEL]),
    ("rewrite", lambda: kumosql.rewrite(MODEL), ["rewrite", MODEL]),
    (
        "rewrite-rule",
        lambda: kumosql.rewrite(MODEL, ["remove_trivial_predicates"]),
        ["rewrite", MODEL, "--rule", "remove_trivial_predicates"],
    ),
    (
        "rewrite-schema",
        lambda: kumosql.rewrite(MODEL, ["remove_trivial_predicates"], schema=SCHEMA),
        ["rewrite", MODEL, "--rule", "remove_trivial_predicates", "--schema", SCHEMA],
    ),
    ("check", lambda: kumosql.check(MODEL), ["check", MODEL]),
    ("lineage", lambda: kumosql.lineage(MODEL), ["lineage", MODEL]),
    ("prove", lambda: kumosql.prove(TIED, TIED), ["prove", TIED, TIED]),
    (
        "prove-ties",
        lambda: kumosql.prove(TIED, TIED, same_tie_breaking=True),
        ["prove", TIED, TIED, "--same-tie-breaking"],
    ),
    (
        "query-containment",
        lambda: kumosql.query_containment(MODEL, "SELECT id FROM items"),
        ["query-containment", MODEL, "SELECT id FROM items"],
    ),
    (
        "query-containment-set-ties",
        lambda: kumosql.query_containment(TIED, TIED, set=True, same_tie_breaking=True),
        ["query-containment", TIED, TIED, "--set", "--same-tie-breaking"],
    ),
    ("facts", lambda: kumosql.facts(PROOFS / "project"), ["facts", PROOFS / "project", "--offline"]),
    (
        "assertions",
        lambda: kumosql.assertions(PROOFS / "project"),
        ["assertions", PROOFS / "project", "--offline"],
    ),
    (
        "assertions-no-documented-keys",
        lambda: kumosql.assertions(
            FIXTURES / "assertions" / "project",
            documented_keys=[FIXTURES / "assertions" / "docs_no_keys"],
        ),
        [
            "assertions",
            FIXTURES / "assertions" / "project",
            "--documented-keys",
            FIXTURES / "assertions" / "docs_no_keys",
            "--offline",
        ],
    ),
    ("checks", lambda: kumosql.checks(FD), ["checks", FD, "--offline"]),
    (
        "business-checks",
        lambda: kumosql.business_checks(BUSINESS),
        ["business-checks", BUSINESS, "--offline"],
    ),
    (
        "cube-plan-contracts",
        lambda: kumosql.cube_plan(
            PROOFS / "cube-plan-request.json",
            contracts=PROOFS / "cube-plan-contracts.yaml",
        ),
        [
            "cube-plan",
            PROOFS / "cube-plan-request.json",
            "--contracts",
            PROOFS / "cube-plan-contracts.yaml",
            "--offline",
        ],
    ),
    (
        "cube-plan-outputs",
        lambda: kumosql.cube_plan_outputs(OUTPUT_SPEC, model=CUBE_MODEL),
        ["cube-plan", "--outputs", OUTPUT_SPEC, "--model", CUBE_MODEL, "--offline"],
    ),
    (
        "cube-plan-flat-outputs",
        lambda: kumosql.cube_plan_outputs(FLAT_SPEC, model=FLAT_MODEL),
        ["cube-plan", "--outputs", FLAT_SPEC, "--model", FLAT_MODEL, "--offline"],
    ),
    (
        "cube-plan-exploratory",
        lambda: kumosql.cube_plan(
            PROOFS / "cube-plan-request.json",
            contracts=PROOFS / "cube-plan-contracts.yaml",
            policy="exploratory",
        ),
        [
            "cube-plan",
            PROOFS / "cube-plan-request.json",
            "--contracts",
            PROOFS / "cube-plan-contracts.yaml",
            "--policy",
            "exploratory",
            "--offline",
        ],
    ),
    (
        "prove-fd",
        lambda: kumosql.prove(GROUPED, REPRESENTATIVE, contracts=FD, schema=PROOFS / "schema.json"),
        ["prove", GROUPED, REPRESENTATIVE, "--contracts", FD, "--schema", PROOFS / "schema.json"],
    ),
    (
        "prove-unknown",
        lambda: kumosql.prove(VOLATILE, VOLATILE),
        ["prove", VOLATILE, VOLATILE],
    ),
    (
        "sql-complexity",
        lambda: kumosql.sql_complexity(MODEL),
        ["sql-complexity", MODEL],
    ),
    (
        "sql-validate",
        lambda: kumosql.sql_validate("SELECT id FROM orders"),
        ["sql-validate", "SELECT id FROM orders"],
    ),
    (
        "sql-script",
        lambda: kumosql.sql_script("DECLARE x INT64; SELECT id FROM orders;"),
        ["sql-script", "DECLARE x INT64; SELECT id FROM orders;"],
    ),
    (
        "translate-duckdb",
        lambda: kumosql.translate_duckdb("SELECT id FROM orders"),
        ["translate-duckdb", "SELECT id FROM orders"],
    ),
    (
        "eval-sql",
        lambda: kumosql.eval_sql(
            "SELECT id, amount * 2 AS doubled FROM shop.orders ORDER BY id",
            tables={
                "tables": {
                    "shop.orders": {
                        "columns": [
                            {"name": "id", "type": "INT64"},
                            {"name": "amount", "type": "FLOAT64"},
                        ],
                        "rows": [[1, 2.5], [2, 3.0]],
                    }
                }
            },
        ),
        [
            "eval",
            "SELECT id, amount * 2 AS doubled FROM shop.orders ORDER BY id",
            "--tables-json",
            '{"tables":{"shop.orders":{"columns":[{"name":"id","type":"INT64"},{"name":"amount","type":"FLOAT64"}],"rows":[[1,2.5],[2,3.0]]}}}',
        ],
    ),
    (
        "facts-propagate",
        lambda: kumosql.facts_propagate(PROOFS / "project", contracts=FD, schema=PROOFS / "schema.json"),
        [
            "facts-propagate",
            PROOFS / "project",
            "--contracts",
            FD,
            "--schema",
            PROOFS / "schema.json",
        ],
    ),
    (
        "contracts-admit",
        lambda: kumosql.contracts_admit(FD, policy="contractual"),
        ["contracts-admit", FD, "--policy", "contractual"],
    ),
    (
        "simplify-fd",
        lambda: kumosql.simplify_fd(
            GROUPED,
            fds={"t": {"functional_dependencies": [{"determinant": ["a"], "dependent": ["b"]}]}},
            schema=PROOFS / "schema.json",
        ),
        [
            "simplify-fd",
            GROUPED,
            "--fds-json",
            '{"t":{"functional_dependencies":[{"determinant":["a"],"dependent":["b"]}]}}',
            "--schema",
            PROOFS / "schema.json",
        ],
    ),
    (
        "simplify-fd-wildcard",
        lambda: kumosql.simplify_fd(
            "SELECT DISTINCT * FROM t",
            fds={"t": {"functional_dependencies": [{"determinant": ["a"], "dependent": ["b"]}]}},
            schema=PROOFS / "schema.json",
        ),
        [
            "simplify-fd",
            "SELECT DISTINCT * FROM t",
            "--fds-json",
            '{"t":{"functional_dependencies":[{"determinant":["a"],"dependent":["b"]}]}}',
            "--schema",
            PROOFS / "schema.json",
        ],
    ),
    (
        "simplify-fd-wildcard-no-schema",
        lambda: kumosql.simplify_fd(
            "SELECT DISTINCT * FROM t",
            fds={"t": {"functional_dependencies": [{"determinant": ["a"], "dependent": ["b"]}]}},
        ),
        [
            "simplify-fd",
            "SELECT DISTINCT * FROM t",
            "--fds-json",
            '{"t":{"functional_dependencies":[{"determinant":["a"],"dependent":["b"]}]}}',
        ],
    ),
    (
        "ties",
        lambda: kumosql.ties(TIED),
        ["ties", TIED],
    ),
    (
        "pipeline-graph",
        lambda: kumosql.pipeline_graph(DATAFORM, schema=SCHEMA),
        ["pipeline-graph", DATAFORM, "--schema", SCHEMA],
    ),
    (
        "impact",
        lambda: kumosql.impact(DATAFORM, "stg_orders", "amount", schema=SCHEMA),
        ["impact", DATAFORM, "--table", "stg_orders", "--column", "amount", "--schema", SCHEMA],
    ),
    (
        "schema-change",
        lambda: kumosql.schema_change(DATAFORM, PROOFS / "schema.json", PROOFS / "schema.json"),
        ["schema-change", DATAFORM, "--before", PROOFS / "schema.json", "--after", PROOFS / "schema.json"],
    ),
    (
        "project-checks",
        lambda: kumosql.project_checks(DATAFORM, schema=SCHEMA),
        ["project-checks", DATAFORM, "--schema", SCHEMA],
    ),
    (
        "column-docs",
        lambda: kumosql.column_docs(DATAFORM, schema=SCHEMA),
        ["column-docs", DATAFORM, "--schema", SCHEMA],
    ),
    (
        "coverage",
        lambda: kumosql.coverage(DATAFORM, schema=SCHEMA),
        ["coverage", DATAFORM, "--schema", SCHEMA],
    ),
    (
        "warehouse-lineage",
        lambda: kumosql.warehouse_lineage(jobs=[HISTORY], schema=SCHEMA),
        ["warehouse-lineage", "--jobs", HISTORY, "--schema", SCHEMA],
    ),
    (
        "warehouse-lineage-shaped",
        lambda: kumosql.warehouse_lineage(
            jobs=[HISTORY],
            schema=SCHEMA,
            chains="shared",
            compact=True,
            detail_job_ids=2,
        ),
        [
            "warehouse-lineage",
            "--jobs",
            HISTORY,
            "--schema",
            SCHEMA,
            "--chains",
            "shared",
            "--compact",
            "--detail-job-ids",
            "2",
        ],
    ),
    (
        "lineage-graph",
        lambda: kumosql.lineage(compiled_graph=GRAPH),
        ["lineage", "--compiled-graph", GRAPH],
    ),
    (
        "lineage-jobs",
        lambda: kumosql.lineage(compiled_graph=str(GRAPH), jobs=HISTORY, schema=SCHEMA),
        ["lineage", "--compiled-graph", GRAPH, "--jobs", HISTORY, "--schema", SCHEMA],
    ),
    ("actions", lambda: kumosql.load_actions(DATAFORM), ["actions", DATAFORM]),
    (
        "actions-schema",
        lambda: kumosql.load_actions(DATAFORM, schema=SCHEMA),
        ["actions", DATAFORM, "--schema", SCHEMA],
    ),
    ("malloy", lambda: kumosql.read_malloy(MALLOY), ["malloy", MALLOY]),
    (
        "malloy-resolve-schema",
        lambda: kumosql.resolve_fields(
            MALLOY,
            "orders",
            ["regions.region_label", "customer.address.city", "customer.zip", "nope.x"],
            schema=SCHEMA,
        ),
        [
            "malloy",
            "resolve",
            MALLOY,
            "orders",
            "regions.region_label",
            "customer.address.city",
            "customer.zip",
            "nope.x",
            "--schema",
            SCHEMA,
        ],
    ),
    (
        "malloy-resolve",
        lambda: kumosql.resolve_fields(MALLOY, "orders", ["customer.address.city"]),
        ["malloy", "resolve", MALLOY, "orders", "customer.address.city"],
    ),
    (
        "transforms-schema",
        lambda: kumosql.transforms(DATAFORM, schema=SCHEMA),
        ["transforms", DATAFORM, "--schema", SCHEMA],
    ),
    (
        "transforms-table",
        lambda: kumosql.transforms(DATAFORM, table="stg_orders"),
        ["transforms", DATAFORM, "--table", "stg_orders"],
    ),
    (
        "transforms-unknown-table",
        lambda: kumosql.transforms(DATAFORM, table="nope"),
        ["transforms", DATAFORM, "--table", "nope"],
    ),
    (
        "untangle-schema",
        lambda: kumosql.untangle(DATAFORM, generated_tags=("gen",), generated_paths=("definitions/gen/",), schema=SCHEMA),
        ["untangle", DATAFORM, "--generated-tag", "gen", "--generated-path", "definitions/gen/", "--schema", SCHEMA],
    ),
    (
        "untangle-groups-and-noise",
        lambda: kumosql.untangle(
            DATAFORM,
            group_by=("tag", "folder"),
            top=5,
            min_nodes=1,
            kinds=("exact_duplicate", "wrapper_model"),
            today="2026-12-19",
        ),
        [
            "untangle", DATAFORM, "--group-by", "tag", "--group-by", "folder", "--top", "5",
            "--min-nodes", "1", "--kinds", "exact_duplicate,wrapper_model", "--today", "2026-12-19",
        ],
    ),
    (
        "semantic-parity-inline",
        lambda: kumosql.semantic_parity(
            "SELECT order_id, amount FROM orders",
            "SELECT order_id, amount, note FROM orders",
            columns=("order_id", "amount"),
        ),
        [
            "semantic-parity",
            "SELECT order_id, amount FROM orders",
            "SELECT order_id, amount, note FROM orders",
            "--columns",
            "order_id,amount",
        ],
    ),
    (
        "semantic-parity-known-differences",
        lambda: kumosql.semantic_parity(
            "SELECT id, amount, status FROM proj.raw.orders",
            "SELECT id, amount FROM proj.raw.orders",
            schema=PARITY_SCHEMA,
            known_differences=PARITY_KNOWN,
        ),
        [
            "semantic-parity",
            "SELECT id, amount, status FROM proj.raw.orders",
            "SELECT id, amount FROM proj.raw.orders",
            "--schema",
            PARITY_SCHEMA,
            "--known-differences",
            PARITY_KNOWN,
        ],
    ),
    (
        "serve-project-equivalence",
        lambda: kumosql.serve(RUNS, "summary", project=DATAFORM, equivalence=True, schema=SCHEMA),
        [
            "serve",
            RUNS,
            "--target",
            "summary",
            "--project",
            DATAFORM,
            "--schema",
            SCHEMA,
            "--equivalence",
        ],
    ),
    (
        "serve-schema",
        lambda: kumosql.serve(RUNS, "proj.core.summary", schema=SCHEMA),
        ["serve", RUNS, "--target", "proj.core.summary", "--schema", SCHEMA],
    ),
    (
        "serve-synthetic",
        lambda: kumosql.serve(RUNS, "summary", project=DATAFORM, synthetic=True, schema=SCHEMA),
        [
            "serve",
            RUNS,
            "--target",
            "summary",
            "--project",
            DATAFORM,
            "--schema",
            SCHEMA,
            "--synthetic",
        ],
    ),
    (
        "tableau",
        lambda: kumosql.scan_tableau(LOCAL / "sales.twb"),
        ["assets", "tableau", LOCAL / "sales.twb"],
    ),
    (
        "notebooks",
        lambda: kumosql.scan_notebook(LOCAL),
        ["assets", "notebook", LOCAL],
    ),
    (
        "catalog-import",
        lambda: kumosql.catalog_import(OPENMETADATA),
        ["catalog", "import", OPENMETADATA],
    ),
    (
        "catalog-import-files",
        lambda: kumosql.catalog_import(
            [OPENMETADATA / "tables.json", OPENMETADATA / "metrics.yaml"]
        ),
        ["catalog", "import", OPENMETADATA / "tables.json", OPENMETADATA / "metrics.yaml"],
    ),
    (
        "change-report",
        lambda: kumosql.change_report(LOCAL / "base", LOCAL / "head", schema=SCHEMA),
        ["change-report", LOCAL / "base", LOCAL / "head", "--schema", SCHEMA],
    ),
    ("mcp-tools", kumosql.mcp_tools, ["mcp", "tools"]),
    ("capabilities", kumosql.capabilities, ["capabilities"]),
    (
        "report-map",
        lambda: kumosql.report_map(
            REPORT_MAP, "daily_sales", REPORT_MAP / "malloy", schema=REPORT_MAP / "schema.json"
        ),
        [
            "report-map", REPORT_MAP, "--report", "daily_sales",
            "--models", REPORT_MAP / "malloy", "--schema", REPORT_MAP / "schema.json",
        ],
    ),
    ("repeated-work", lambda: kumosql.repeated_work(DATAFORM), ["repeated-work", DATAFORM]),
    ("infer-schema", lambda: kumosql.infer_schema(DATAFORM), ["infer-schema", DATAFORM]),
    (
        "mcp-call",
        lambda: kumosql.mcp_call(DATAFORM, "list_tables"),
        ["mcp", "call", DATAFORM, "list_tables"],
    ),
    (
        "mcp-call-arguments",
        lambda: kumosql.mcp_call(
            DATAFORM, "describe_table", {"table": "summary", "max_bytes": 1000}, schema=SCHEMA
        ),
        [
            "mcp", "call", DATAFORM, "describe_table", "--arguments", LOCAL / "describe.json",
            "--schema", SCHEMA,
        ],
    ),
    (
        "containment-contained",
        lambda: kumosql.containment(PROFILES, "sales.region_code", "regions.code"),
        ["containment", PROFILES, "sales.region_code", "regions.code"],
    ),
    (
        "containment-not-contained",
        lambda: kumosql.containment(PROFILES, "sales.country", "regions.code"),
        ["containment", PROFILES, "sales.country", "regions.code"],
    ),
    (
        "to-sqlx-file",
        lambda: kumosql.to_sqlx(WORKBOOK),
        ["to-sqlx", WORKBOOK],
    ),
    (
        "to-sqlx-text",
        lambda: kumosql.to_sqlx(sql=WORKBOOK.read_bytes().decode("utf-8")),
        ["to-sqlx", WORKBOOK],
    ),
    (
        "table-profile",
        lambda: kumosql.table_profile(PARITY_PROJECT, schema=PARITY_SCHEMA),
        ["table-profile", PARITY_PROJECT, "--schema", PARITY_SCHEMA],
    ),
    (
        "duplicates",
        lambda: kumosql.duplicates(PARITY_PROJECT, min_nodes=1, schema=PARITY_SCHEMA),
        ["duplicates", PARITY_PROJECT, "--min-nodes", "1", "--schema", PARITY_SCHEMA],
    ),
    (
        "overlap",
        lambda: kumosql.overlap(DATAFORM, model="summary", schema=SCHEMA),
        ["overlap", DATAFORM, "--model", "summary", "--schema", SCHEMA],
    ),
    (
        "rollups",
        lambda: kumosql.rollups(DATAFORM, model="summary", schema=SCHEMA),
        ["rollups", DATAFORM, "--model", "summary", "--schema", SCHEMA],
    ),
    (
        "overlap-min-coverage",
        lambda: kumosql.overlap(DATAFORM, model="summary", min_coverage=0.9, schema=SCHEMA),
        [
            "overlap", DATAFORM, "--model", "summary", "--min-coverage", "0.9",
            "--schema", SCHEMA,
        ],
    ),
    (
        "rollups-min-coverage",
        lambda: kumosql.rollups(DATAFORM, model="summary", min_coverage=0.25, schema=SCHEMA),
        [
            "rollups", DATAFORM, "--model", "summary", "--min-coverage", "0.25",
            "--schema", SCHEMA,
        ],
    ),
    (
        "model-reuse",
        lambda: kumosql.model_reuse(
            "SELECT id, amount FROM orders WHERE amount > 10",
            "SELECT id, amount FROM orders WHERE amount > 0",
            schema=PARITY_SCHEMA,
        ),
        [
            "model-reuse",
            "SELECT id, amount FROM orders WHERE amount > 10",
            "SELECT id, amount FROM orders WHERE amount > 0",
            "--schema",
            PARITY_SCHEMA,
        ],
    ),
    (
        "view-candidates",
        lambda: kumosql.view_candidates(workload=PARITY_WORKLOAD, min_support=2, budget=1),
        ["view-candidates", "--workload", PARITY_WORKLOAD, "--min-support", "2", "--budget", "1"],
    ),
    (
        "reconcile-sql",
        lambda: kumosql.reconcile_sql(
            "proj.raw.orders",
            "SELECT id, customer_id, amount FROM proj.raw.orders",
            ["id"],
            schema=PARITY_SCHEMA,
        ),
        [
            "reconcile-sql",
            "--left",
            "proj.raw.orders",
            "--right",
            "SELECT id, customer_id, amount FROM proj.raw.orders",
            "--key",
            "id",
            "--schema",
            PARITY_SCHEMA,
        ],
    ),
    (
        "fingerprint-sql",
        lambda: kumosql.fingerprint_sql(
            before="proj.raw.orders",
            after="proj.raw.customers",
            keys=["id"],
            limit=10,
            schema=PARITY_SCHEMA,
        ),
        [
            "fingerprint-sql",
            "--before",
            "proj.raw.orders",
            "--after",
            "proj.raw.customers",
            "--key",
            "id",
            "--limit",
            "10",
            "--schema",
            PARITY_SCHEMA,
        ],
    ),
    (
        "key-check-sql",
        lambda: kumosql.key_check_sql(
            "proj.raw.orders",
            ["customer_id"],
            join="proj.raw.customers",
            on=["customer_id=id"],
            split="left:status",
            schema=PARITY_SCHEMA,
        ),
        [
            "key-check-sql",
            "proj.raw.orders",
            "--key",
            "customer_id",
            "--join",
            "proj.raw.customers",
            "--on",
            "customer_id=id",
            "--split",
            "left:status",
            "--schema",
            PARITY_SCHEMA,
        ],
    ),
    (
        "join-order",
        lambda: kumosql.join_order(
            "SELECT o.amount, c.region FROM orders AS o JOIN customers AS c ON o.customer_id = c.id",
            PARITY_STATS,
            model="cout",
        ),
        [
            "join-order",
            "SELECT o.amount, c.region FROM orders AS o JOIN customers AS c ON o.customer_id = c.id",
            "--stats",
            PARITY_STATS,
            "--model",
            "cout",
        ],
    ),
    (
        "incremental",
        lambda: kumosql.incremental(INC_PROJECT, seeds=5, batches=2),
        ["incremental", INC_PROJECT, "--seeds", "5", "--batches", "2"],
    ),
    (
        "ci-check",
        lambda: kumosql.ci_check(LOCAL / "base", LOCAL / "head", fail_on_unproven=True),
        ["ci-check", LOCAL / "base", LOCAL / "head", "--fail-on-unproven"],
    ),
    (
        "consolidate",
        lambda: kumosql.consolidate(
            PARITY_PROJECT, ["stg_orders"], "sales_daily", schema=PARITY_SCHEMA
        ),
        [
            "consolidate",
            PARITY_PROJECT,
            "--table",
            "stg_orders",
            "--target",
            "sales_daily",
            "--schema",
            PARITY_SCHEMA,
        ],
    ),
    (
        "shared-models",
        lambda: kumosql.shared_models(PARITY_PROJECT, min_nodes=1, schema=PARITY_SCHEMA),
        ["shared-models", PARITY_PROJECT, "--min-nodes", "1", "--schema", PARITY_SCHEMA],
    ),
    (
        "shared-models-tiers",
        lambda: kumosql.shared_models(
            PARITY_PROJECT, min_nodes=1, schema=PARITY_SCHEMA, tiers=True
        ),
        [
            "shared-models",
            PARITY_PROJECT,
            "--min-nodes",
            "1",
            "--schema",
            PARITY_SCHEMA,
            "--tiers",
        ],
    ),
    (
        "shared-models-near-duplicates",
        lambda: kumosql.shared_models(
            PARITY_PROJECT, min_nodes=1, schema=PARITY_SCHEMA, near_duplicates=True
        ),
        [
            "shared-models",
            PARITY_PROJECT,
            "--min-nodes",
            "1",
            "--schema",
            PARITY_SCHEMA,
            "--near-duplicates",
        ],
    ),
    (
        "minimize",
        lambda: kumosql.minimize(
            PARITY_TABLES, ["sales_daily"], max_steps=10, schema=PARITY_SCHEMA
        ),
        [
            "minimize",
            PARITY_TABLES,
            "--protect",
            "sales_daily",
            "--max-steps",
            "10",
            "--schema",
            PARITY_SCHEMA,
        ],
    ),
    (
        "reduce",
        lambda: kumosql.reduce(
            PARITY_PROJECT, ["sales_daily"], max_seconds=15.0, schema=PARITY_SCHEMA
        ),
        [
            "reduce",
            PARITY_PROJECT,
            "--keep",
            "sales_daily",
            "--max-seconds",
            "15",
            "--schema",
            PARITY_SCHEMA,
        ],
    ),
    (
        "minimize-max-sql-bytes",
        lambda: kumosql.minimize(
            PARITY_TABLES, ["sales_daily"], max_sql_bytes=10, schema=PARITY_SCHEMA
        ),
        [
            "minimize",
            PARITY_TABLES,
            "--protect",
            "sales_daily",
            "--max-sql-bytes",
            "10",
            "--schema",
            PARITY_SCHEMA,
        ],
    ),
    (
        "reduce-max-sql-bytes",
        lambda: kumosql.reduce(
            PARITY_PROJECT,
            ["sales_daily"],
            max_seconds=15.0,
            max_sql_bytes=20,
            schema=PARITY_SCHEMA,
        ),
        [
            "reduce",
            PARITY_PROJECT,
            "--keep",
            "sales_daily",
            "--max-seconds",
            "15",
            "--max-sql-bytes",
            "20",
            "--schema",
            PARITY_SCHEMA,
        ],
    ),
    (
        "advisor",
        lambda: kumosql.advisor(
            PARITY_PROJECT, jobs=PARITY_JOBS, sizes=PARITY_SIZES, schema=PARITY_SCHEMA
        ),
        [
            "advisor",
            PARITY_PROJECT,
            "--jobs",
            PARITY_JOBS,
            "--sizes",
            PARITY_SIZES,
            "--schema",
            PARITY_SCHEMA,
        ],
    ),
    (
        "metric-definition",
        lambda: kumosql.metric_definition(
            METRICS / "project", model="orders_enriched", schema=METRICS / "schema.json"
        ),
        [
            "metric-definition",
            METRICS / "project",
            "--model",
            "orders_enriched",
            "--schema",
            METRICS / "schema.json",
        ],
    ),
    (
        "metric-diff",
        lambda: kumosql.metric_diff(
            METRIC_DIFF / "project",
            left="revenue_a.revenue",
            right="revenue_b.revenue",
            schema=METRIC_DIFF / "schema.json",
        ),
        [
            "metric-diff",
            METRIC_DIFF / "project",
            "--left",
            "revenue_a.revenue",
            "--right",
            "revenue_b.revenue",
            "--schema",
            METRIC_DIFF / "schema.json",
        ],
    ),
    (
        "metric-candidates",
        lambda: kumosql.metric_candidates(
            METRIC_CANDIDATES / "project",
            abbreviations={"rev": "revenue"},
            candidate_threshold=0.4,
            schema=METRIC_CANDIDATES / "schema.json",
        ),
        [
            "metric-candidates",
            METRIC_CANDIDATES / "project",
            "--abbreviation",
            "rev=revenue",
            "--candidate-threshold",
            "0.4",
            "--schema",
            METRIC_CANDIDATES / "schema.json",
        ],
    ),
    (
        "metric-proof",
        lambda: kumosql.metric_proof(
            METRIC_PROOF / "project",
            left="units_all.units",
            right="units_paid.units",
            top=3,
            tolerance="abs:0.5",
            schema=METRIC_PROOF / "schema.json",
        ),
        [
            "metric-proof",
            METRIC_PROOF / "project",
            "--left",
            "units_all.units",
            "--right",
            "units_paid.units",
            "--top",
            "3",
            "--tolerance",
            "abs:0.5",
            "--schema",
            METRIC_PROOF / "schema.json",
        ],
    ),
    (
        "metric-consistency",
        lambda: kumosql.metric_consistency(
            METRIC_CANDIDATES / "project",
            as_of="2026-06-01",
            data_dir=FIXTURES / "no_crosswalk",
            schema=METRIC_CANDIDATES / "schema.json",
        ),
        [
            "metrics",
            "consistency",
            METRIC_CANDIDATES / "project",
            "--as-of",
            "2026-06-01",
            "--data-dir",
            FIXTURES / "no_crosswalk",
            "--schema",
            METRIC_CANDIDATES / "schema.json",
        ],
    ),
    (
        "duplicate-drift",
        lambda: kumosql.duplicate_drift(
            DUPLICATE_DRIFT / "project",
            schema=DUPLICATE_DRIFT / "schema.json",
        ),
        [
            "duplicate-drift",
            DUPLICATE_DRIFT / "project",
            "--schema",
            DUPLICATE_DRIFT / "schema.json",
        ],
    ),
    (
        "job-lineage-compare",
        lambda: kumosql.job_lineage_compare(
            JOB_LINEAGE / "project",
            JOB_LINEAGE / "jobs.jsonl",
            mapping={
                "job_id": "id",
                "table": "tbl",
                "column": "cols",
                "user": "who",
                "time": "ts",
            },
            window_start="2026-11-01",
            window_end="2026-12-01",
            schema=JOB_LINEAGE / "schema.json",
        ),
        [
            "job-lineage-compare",
            JOB_LINEAGE / "project",
            "--job-lineage",
            JOB_LINEAGE / "jobs.jsonl",
            "--map",
            "job_id=id",
            "--map",
            "table=tbl",
            "--map",
            "column=cols",
            "--map",
            "user=who",
            "--map",
            "time=ts",
            "--from",
            "2026-11-01",
            "--to",
            "2026-12-01",
            "--schema",
            JOB_LINEAGE / "schema.json",
        ],
    ),
]


@pytest.mark.parametrize("call,args", [(c, a) for _, c, a in CASES], ids=[n for n, _, _ in CASES])
def test_document_equals_the_binary_output(kumosql_bin: Path, call: Call, args: list[Any]) -> None:
    run = run_cli(kumosql_bin, args)
    assert run.returncode == 0, run.stderr
    document = call()
    assert isinstance(document, dict)
    assert list(document)[:2] == ["schema", "kumosql_version"]
    assert document["kumosql_version"] == kumosql.__version__
    assert_same_document(document, run.stdout)


def test_metric_acknowledge_and_the_gate(tmp_path: Path) -> None:
    project = METRIC_CANDIDATES / "project"
    schema = METRIC_CANDIDATES / "schema.json"
    common = {"as_of": "2026-06-01", "data_dir": tmp_path, "schema": schema}
    before = kumosql.metric_consistency(project, **common)
    baseline = tmp_path / "baseline.json"
    baseline.write_text(json.dumps(before))
    # Nothing is new against its own report; a baseline without the divergences makes them new.
    same = kumosql.metric_consistency(
        project, baseline=baseline, fail_on=["new-metric-divergence"], **common
    )
    assert same["gate"]["tripped"] is False
    empty = dict(before, divergences=[])
    baseline.write_text(json.dumps(empty))
    tripped = kumosql.metric_consistency(
        project, baseline=baseline, fail_on=["new-metric-divergence"], **common
    )
    assert tripped["gate"]["tripped"] is True
    assert tripped["gate"]["enforced"] is True
    # An acknowledged pair never counts as new.
    recorded = kumosql.metric_acknowledge(
        project,
        left="refund_rate_by_customer.refund_rate",
        right="refunded_share_by_customer.pct_refunded",
        explanation="reported as a percentage on purpose",
        **common,
    )
    assert recorded["recorded"]["status"] == "differs"
    after = kumosql.metric_consistency(
        project, baseline=baseline, fail_on=["new-metric-divergence"], **common
    )
    assert after["summary"]["acknowledged_divergences"] == 1
    assert len(after["gate"]["new_divergences"]) == len(tripped["gate"]["new_divergences"]) - 1
    with pytest.raises(kumosql.KumoSQLError) as caught:
        kumosql.metric_consistency(project, fail_on=["new-metric-divergence"], **common)
    assert caught.value.kind == "bad_arguments"


@pytest.mark.parametrize("command", kumosql.COMMANDS)
def test_json_schema_equals_the_binary_output(kumosql_bin: Path, command: str) -> None:
    run = run_cli(kumosql_bin, ["schema", command])
    assert run.returncode == 0, run.stderr
    assert_same_document(kumosql.json_schema(command), run.stdout)


# ---------------------------------------------------------------------------- errors

ERROR_CASES: list[tuple[str, str, Call, list[Any]]] = [
    (
        "catalog-import-missing",
        "not_found",
        lambda: kumosql.catalog_import(OPENMETADATA / "missing.json"),
        ["catalog", "import", OPENMETADATA / "missing.json"],
    ),
    ("bad-contracts", "bad_input", lambda: kumosql.checks(SCHEMA), ["checks", SCHEMA]),
    (
        "prove-missing",
        "not_found",
        lambda: kumosql.prove(GROUPED, GROUPED, contracts=PROOFS / "missing.json"),
        ["prove", GROUPED, GROUPED, "--contracts", PROOFS / "missing.json"],
    ),
    (
        "wrong-asset-kind",
        "bad_input",
        lambda: kumosql.scan_notebook(LOCAL / "sales.twb"),
        ["assets", "notebook", LOCAL / "sales.twb"],
    ),
    (
        "missing-snapshot",
        "not_found",
        lambda: kumosql.change_report(DATAFORM, LOCAL / "missing"),
        ["change-report", DATAFORM, LOCAL / "missing"],
    ),
    (
        "unsupported-tool",
        "bad_arguments",
        lambda: kumosql.mcp_call(DATAFORM, "profile_table"),
        ["mcp", "call", DATAFORM, "profile_table"],
    ),
    (
        "unsupported-arguments",
        "bad_arguments",
        lambda: kumosql.mcp_call(DATAFORM, "list_tables", {"run": True}),
        ["mcp", "call", DATAFORM, "list_tables", "--arguments", LOCAL / "unsafe.json"],
    ),
    (
        "lineage-invalid-graph",
        "bad_input",
        lambda: kumosql.lineage(compiled_graph=HISTORY),
        ["lineage", "--compiled-graph", HISTORY],
    ),
    (
        "lineage-invalid-jobs",
        "bad_input",
        lambda: kumosql.lineage(compiled_graph=GRAPH, jobs=BAD_JOBS),
        ["lineage", "--compiled-graph", GRAPH, "--jobs", BAD_JOBS],
    ),
    (
        "missing-project",
        "not_found",
        lambda: kumosql.load_actions(FIXTURES / "no_such_project"),
        ["actions", FIXTURES / "no_such_project"],
    ),
    (
        "models-not-a-folder",
        "not_readable",
        lambda: kumosql.read_malloy(SCHEMA),
        ["malloy", SCHEMA],
    ),
    (
        "bad-schema-file",
        "bad_schema_file",
        lambda: kumosql.load_actions(DATAFORM, schema=BAD_SCHEMA),
        ["actions", DATAFORM, "--schema", BAD_SCHEMA],
    ),
    (
        "missing-schema-file",
        "not_found",
        lambda: kumosql.transforms(DATAFORM, schema=FIXTURES / "no_such_schema.json"),
        ["transforms", DATAFORM, "--schema", FIXTURES / "no_such_schema.json"],
    ),
    (
        "run-file-not-malloy",
        "not_readable",
        lambda: kumosql.serve(SCHEMA, "summary"),
        ["serve", SCHEMA, "--target", "summary"],
    ),
    (
        "blank-target",
        "bad_arguments",
        lambda: kumosql.serve(RUNS, "  "),
        ["serve", RUNS, "--target", "  "],
    ),
    (
        "profiles-not-profiles",
        "bad_input",
        lambda: kumosql.containment(SCHEMA, "a.b", "c.d"),
        ["containment", SCHEMA, "a.b", "c.d"],
    ),
    (
        "selector-matches-nothing",
        "bad_arguments",
        lambda: kumosql.containment(PROFILES, "nope.x", "regions.code"),
        ["containment", PROFILES, "nope.x", "regions.code"],
    ),
]


@pytest.mark.parametrize(
    "kind,call", [(k, c) for _, k, c, _ in ERROR_CASES], ids=[n for n, _, _, _ in ERROR_CASES]
)
def test_input_errors_raise_kumosql_error(kind: str, call: Call) -> None:
    with pytest.raises(kumosql.KumoSQLError) as caught:
        call()
    assert caught.value.kind == kind
    assert issubclass(type(caught.value), ValueError)
    assert str(caught.value) == caught.value.message


@pytest.mark.parametrize(
    "call,args", [(c, a) for _, _, c, a in ERROR_CASES], ids=[n for n, _, _, _ in ERROR_CASES]
)
def test_errors_match_the_binary_error_document(
    kumosql_bin: Path, call: Call, args: list[Any]
) -> None:
    run = run_cli(kumosql_bin, args)
    assert run.returncode == 2
    expected = json.loads(run.stdout.decode("utf-8"))["error"]
    with pytest.raises(kumosql.KumoSQLError) as caught:
        call()
    assert (caught.value.kind, caught.value.message) == (expected["kind"], expected["message"])


def test_packaged_tableau_custom_sql(kumosql_bin: Path, tmp_path: Path) -> None:
    package = tmp_path / "bundle.twbx"
    workbook = (LOCAL / "sales.twb").read_text(encoding="utf-8").replace(
        '<relation type="table" name="orders" table="[demo.sales].[orders]" />',
        '<relation type="text" name="regions">SELECT * FROM demo.sales.regions</relation>',
    )
    with zipfile.ZipFile(package, "w") as archive:
        archive.writestr("sales.twb", workbook)
    document = kumosql.scan_tableau(package)
    assert document["references"][0]["table"] == "demo.sales.regions"
    assert document["references"][0]["origin"] == "parsed"
    run = run_cli(kumosql_bin, ["assets", "tableau", package])
    assert run.returncode == 0
    assert_same_document(document, run.stdout)
    assert list(tmp_path.iterdir()) == [package]


def test_asset_folders_skip_linked_files(tmp_path: Path) -> None:
    link = tmp_path / "linked.ipynb"
    try:
        link.symlink_to(LOCAL / "sales.ipynb")
    except OSError:
        pytest.skip("creating symlinks is unavailable")
    assert kumosql.scan_notebook(tmp_path)["files"] == 0
    explicit = kumosql.scan_notebook(link)
    assert explicit["references"][0]["file"] == "sales.ipynb"


def test_local_reports_leave_inputs_and_home_untouched(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    folder = shutil.copytree(LOCAL, tmp_path / "inputs")
    monkeypatch.setenv("KUMOSQL_HOME", str(tmp_path / "home"))
    monkeypatch.chdir(tmp_path)

    def snapshot() -> dict[Path, bytes | None]:
        return {p: p.read_bytes() if p.is_file() else None for p in tmp_path.rglob("*")}

    before = snapshot()
    kumosql.scan_tableau(folder)
    kumosql.scan_notebook(folder / "sales.ipynb")
    kumosql.change_report(folder / "base", folder / "head")
    kumosql.mcp_tools()
    kumosql.mcp_call(folder / "head", "describe_table", {"table": "summary"})
    with pytest.raises(kumosql.KumoSQLError) as caught:
        kumosql.mcp_call(folder / "head", "describe_table", {"table": "unused_private_text"})
    assert caught.value.kind == "bad_arguments"
    assert "unused_private_text" not in caught.value.message
    assert snapshot() == before


def test_saved_facts_supply_proofs_and_assertions(tmp_path: Path) -> None:
    report = kumosql.facts(PROOFS / "project")
    path = tmp_path / "facts.json"
    path.write_text(json.dumps(report), encoding="utf-8")
    checks = kumosql.checks(path)["checks"]
    assert [c["fact"] for c in checks] == [f["id"] for f in report["mined"]]
    assert all(c["dataform_assertion"]["status"] == "generated" for c in checks)
    assert any("demo.mart.orders" in c["dataform_assertion"]["source"] for c in checks)
    left = "SELECT DISTINCT id FROM `demo.mart.orders`"
    right = "SELECT id FROM `demo.mart.orders`"
    proof = kumosql.prove(left, right, contracts=path)
    assert proof["status"] == "proven"
    assert proof["contract_assumptions"] and proof["excluded_contracts"]
    # The facts declare no column type, so dropping DISTINCT over the key also rests on the
    # disclosed premise that the key compares by exact value (no case-insensitive collation).
    premise = (
        "compares by exact value: binary collation, no FLOAT64 (assumed; its type does not say)"
    )
    assert any(a.endswith(".id " + premise) for a in proof["assumptions"]), proof["assumptions"]
    assert {c["fact"] for c in checks if c["disabled"]}.isdisjoint(proof["applied_facts"])
    assert set(tmp_path.iterdir()) == {path}


@pytest.mark.parametrize(
    "claim",
    [
        {"origin": "hypothesis"},
        {"observations": [{"result": "failed", "observed_at": 100}]},
        {"expires_at": 200},
    ],
)
def test_untrusted_contracts_cannot_prove_grouping(tmp_path: Path, claim: dict[str, Any]) -> None:
    manifest = json.loads(FD.read_text(encoding="utf-8"))
    manifest["contracts"][0].update(claim)
    path = tmp_path / "claims.json"
    path.write_text(json.dumps(manifest), encoding="utf-8")
    proof = kumosql.prove(GROUPED, REPRESENTATIVE, contracts=path)
    assert proof["status"] != "proven"
    assert not proof["applied_facts"] and proof["excluded_contracts"]


def test_query_diagnostics_do_not_repeat_input() -> None:
    with pytest.raises(kumosql.KumoSQLError) as error:
        kumosql.prove("SELECT 'private_literal", GROUPED, contracts=FD)
    assert error.value.kind == "bad_input"
    assert "private_literal" not in str(error.value)


def test_lineage_keeps_query_and_file_inputs_separate() -> None:
    for kwargs in ({"compiled_graph": GRAPH}, {"jobs": HISTORY}, {"schema": SCHEMA}):
        with pytest.raises(kumosql.KumoSQLError) as caught:
            kumosql.lineage("SELECT 'private'", **kwargs)
        assert caught.value.kind == "bad_arguments"
        assert "private" not in caught.value.message


def test_warehouse_lineage_jsonl_returns_records() -> None:
    document = kumosql.warehouse_lineage(jobs=[HISTORY], schema=SCHEMA)
    records = kumosql.warehouse_lineage(jobs=[HISTORY], schema=SCHEMA, format="jsonl")
    assert isinstance(records, list)
    assert records[0]["record"] == "header"
    assert records[0]["schema"] == "kumosql/warehouse-lineage-records/v1"
    kinds = [record["record"] for record in records]
    assert kinds[:3] == ["header", "inputs", "summary"]
    tables = [record for record in records if record["record"] == "table"]
    assert len(tables) == len(document["tables"])
    assert kumosql.warehouse_lineage(jobs=[HISTORY], schema=SCHEMA, format="jsonl") == records


def test_warehouse_lineage_output_options_are_checked() -> None:
    for kwargs in ({"format": "xml"}, {"chains": "some"}):
        with pytest.raises(kumosql.KumoSQLError) as caught:
            kumosql.warehouse_lineage(jobs=[HISTORY], schema=SCHEMA, **kwargs)
        assert caught.value.kind == "bad_arguments"


def test_resolve_fields_needs_a_path() -> None:
    with pytest.raises(kumosql.KumoSQLError) as caught:
        kumosql.resolve_fields(MALLOY, "orders", [])
    assert caught.value.kind == "bad_arguments"


def test_resolve_fields_rejects_a_single_string() -> None:
    with pytest.raises(TypeError):
        kumosql.resolve_fields(MALLOY, "orders", "regions.region_label")


def test_unknown_schema_command() -> None:
    with pytest.raises(kumosql.KumoSQLError) as caught:
        kumosql.json_schema("nope")
    assert caught.value.kind == "bad_arguments"
    assert "nope" not in caught.value.message
    for command in kumosql.COMMANDS:
        assert command in caught.value.message


def test_messages_name_files_only() -> None:
    with pytest.raises(kumosql.KumoSQLError) as caught:
        kumosql.load_actions(DATAFORM, schema=BAD_SCHEMA)
    assert str(FIXTURES) not in caught.value.message
    assert "bad_schema.json" in caught.value.message


def test_error_pickles() -> None:
    error = kumosql.KumoSQLError("not_found", "the models folder x does not exist")
    copy = pickle.loads(pickle.dumps(error))
    assert (copy.kind, copy.message, str(copy)) == (error.kind, error.message, str(error))


def test_wrong_argument_type_is_a_type_error() -> None:
    with pytest.raises(TypeError):
        kumosql.load_actions(42)  # type: ignore[arg-type]


# ---------------------------------------------------------------------------- paths, schemas


def test_paths_accept_str_and_pathlib() -> None:
    assert isinstance(DATAFORM, Path)
    from_path = kumosql.transforms(DATAFORM, schema=SCHEMA)
    from_str = kumosql.transforms(str(DATAFORM), schema=str(SCHEMA))
    assert ordered(from_path) == ordered(from_str)
    assert kumosql.serve(RUNS, "proj.core.summary", schema=SCHEMA) == kumosql.serve(
        str(RUNS), "proj.core.summary", schema=str(SCHEMA)
    )


def test_paths_accept_any_path_like() -> None:
    class Where:
        def __init__(self, path: Path) -> None:
            self.path = path

        def __fspath__(self) -> str:
            return str(self.path)

    assert kumosql.read_malloy(Where(MALLOY)) == kumosql.read_malloy(MALLOY)


def test_inline_queries_without_a_project() -> None:
    assert kumosql.format_sql("select 1")["sql"].strip() == "SELECT 1"
    assert '${ref("items")}' in kumosql.format_sql(MODEL)["sql"]
    assert "1 = 1" not in kumosql.rewrite(MODEL, ["remove_trivial_predicates"])["sql"]
    assert kumosql.check(TIED)["ties"]["findings"][0]["function"] == "ROW_NUMBER"
    assert kumosql.lineage(MODEL)["tables"] == ["items"]
    assert kumosql.prove("SELECT 1 + 2 AS n", "SELECT 3 AS n")["status"] == "proven"
    assert kumosql.query_containment(MODEL, "SELECT id FROM items")["status"] == "contained"


@pytest.mark.parametrize("compare", [kumosql.prove, kumosql.query_containment])
def test_same_tie_breaking_is_explicit(compare: Callable[..., dict[str, Any]]) -> None:
    # Byte-identical sources are proven by reflexivity under a stated premise, so compare TIED
    # with the same query written in other letter case: only the tie-breaking premise can prove it.
    assert compare(TIED, TIED_RECASED)["status"] == "unknown"
    result = compare(TIED, TIED_RECASED, same_tie_breaking=True)
    assert result["status"] in ("proven", "contained")
    assert any("same way" in note and "window" in note for note in result["assumptions"])


@pytest.mark.parametrize("call", [kumosql.format_sql, kumosql.rewrite, kumosql.check, kumosql.lineage])
def test_invalid_inline_input_is_private(call: Callable[[str], dict[str, Any]]) -> None:
    with pytest.raises(kumosql.KumoSQLError) as caught:
        call("SELECT 'synthetic_private_marker")
    assert caught.value.kind == "bad_input"
    assert "synthetic_private_marker" not in str(caught.value)


def test_rewrite_reports_applied_and_skipped_rules() -> None:
    result = kumosql.rewrite(
        MODEL, ["remove_trivial_predicates"], facts={"items": {"unique_keys": [["id"]]}}
    )
    assert result["applied_rules"] == ["remove_trivial_predicates"]
    assert result["skipped_rules"] == []


def test_json_schema_returns_dicts() -> None:
    assert kumosql.COMMANDS == (
        "actions",
        "malloy",
        "malloy-resolve",
        "check-malloy",
        "transforms",
        "untangle",
        "serve",
        "containment",
        "to-sqlx",
        "fix",
        "format",
        "rewrite",
        "prove",
        "check",
        "lineage",
        "query-containment",
        "assets",
        "change-report",
        "mcp-tools",
        "mcp-call",
        "facts",
        "checks",
        "business-checks",
        "cube-plan",
        "semantic-parity",
        "sql-complexity",
        "sql-validate",
        "sql-script",
        "translate-duckdb",
        "eval",
        "facts-propagate",
        "contracts-admit",
        "simplify-fd",
        "ties",
        "pipeline-graph",
        "impact",
        "schema-change",
        "project-checks",
        "column-docs",
        "coverage",
        "warehouse-lineage",
        "table-profile",
        "duplicates",
        "overlap",
        "rollups",
        "model-reuse",
        "view-candidates",
        "reconcile-sql",
        "fingerprint-sql",
        "key-check-sql",
        "infer-schema",
        "join-order",
        "incremental",
        "ci-check",
        "consolidate",
        "shared-models",
        "minimize",
        "reduce",
        "advisor",
        "metric-definition",
        "metric-diff",
        "metric-candidates",
        "metric-proof",
        "metric-consistency",
        "metric-acknowledge",
        "duplicate-drift",
        "job-lineage-compare",
        "baseline-write",
        "baseline-update",
        "verify",
        "apply-plan",
        "plan-refactor",
        "suggest-tests",
        "shared-core",
        "config",
        "assertions",
        "usage",
        "repeated-work",
        "find-expression",
        "definition-conflicts",
        "policy-tags",
        "boundary",
        "shared-logic",
        "filter-pushdown",
        "report-map",
        "equivalence-list",
        "equivalence-add",
        "equivalence-remove",
        "equivalence-suggest",
        "replay",
        "cache-clear",
        "catalog-import",
        "capabilities",
        "error",
    )
    for command in kumosql.COMMANDS:
        schema = kumosql.json_schema(command)
        assert isinstance(schema, dict)
        assert schema["$schema"] == "https://json-schema.org/draft/2020-12/schema"
        assert schema["properties"]["schema"]["const"] == f"kumosql/{command}/v1"


def test_documents_name_their_schema() -> None:
    assert kumosql.load_actions(DATAFORM)["schema"] == "kumosql/actions/v1"
    assert kumosql.read_malloy(MALLOY)["schema"] == "kumosql/malloy/v1"
    doc = kumosql.containment(PROFILES, "sales.region_code", "regions.code")
    assert list(doc)[:4] == ["schema", "kumosql_version", "a", "b"]
    assert doc["status"] == "contained"


def test_calls_run_from_several_threads() -> None:
    expected = kumosql.transforms(DATAFORM, schema=SCHEMA)
    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
        results = list(pool.map(lambda _: kumosql.transforms(DATAFORM, schema=SCHEMA), range(8)))
    assert all(ordered(r) == ordered(expected) for r in results)


def test_inline_schema_sources() -> None:
    ddl = FIXTURES / "orders.sql"
    assert kumosql.transforms(DATAFORM, schema_text=ddl.read_text()) == kumosql.transforms(
        DATAFORM, schema=ddl
    )
    args = (MALLOY, "orders", ["customer.address.city"])
    expected = kumosql.resolve_fields(*args, schema=SCHEMA)
    assert expected["results"][0]["status"] == "ok"
    assert kumosql.resolve_fields(*args, schema=json.loads(SCHEMA.read_text())) == expected
    assert kumosql.resolve_fields(*args, schema_text=SCHEMA.read_text()) == expected
    assert kumosql.resolve_fields(*args)["results"][0]["status"] != "ok"


def test_column_map_schema() -> None:
    args = (MALLOY, "orders", ["customer.address.city", "customer.zip"])
    column_map = {
        "proj.raw.orders": {
            "description": "One row per order.",
            "columns": {
                "id": {"type": "INTEGER", "description": "Order id"},
                "customer": {
                    "type": "RECORD",
                    "fields": {
                        "id": {"type": "INT64"},
                        "address": {"type": "RECORD", "fields": {"city": "STRING"}},
                    },
                },
            },
        }
    }
    doc = kumosql.resolve_fields(*args, schema=column_map)
    assert [r["status"] for r in doc["results"]] == ["ok", "missing"]
    assert kumosql.resolve_fields(*args, schema_text=json.dumps(column_map)) == doc
    bad = {"private_table": {"columns": {"c": {"mode": "private_marker"}}}}
    with pytest.raises(kumosql.KumoSQLError) as exc:
        kumosql.resolve_fields(*args, schema=bad)
    assert exc.value.kind == "bad_schema_file"
    assert "mode" in str(exc.value) and "private_" not in str(exc.value)


def test_inline_schema_errors() -> None:
    for schema in [SCHEMA, {}]:
        with pytest.raises(kumosql.KumoSQLError) as exc:
            kumosql.load_actions(DATAFORM, schema=schema, schema_text="private_marker")
        assert exc.value.kind == "bad_arguments"
        assert "private_marker" not in str(exc.value)
    for text in ["", "{}", "CREATE TABLE private_marker ("]:
        with pytest.raises(kumosql.KumoSQLError) as exc:
            kumosql.containment_values([], [], schema_text=text)
        assert exc.value.kind == "bad_schema_file"
        assert "private_marker" not in str(exc.value)


def test_containment_in_memory_profiles() -> None:
    a, b = "sales.region_code", "regions.code"
    text = PROFILES.read_text(encoding="utf-8")
    profiles = json.loads(text)
    expected = kumosql.containment(PROFILES, a, b)
    assert kumosql.containment_json(text, a, b) == expected
    assert kumosql.containment(profiles, a, b) == expected
    assert kumosql.containment(profiles["profiles"], a, b) == expected
    assert kumosql.containment(profiles["profiles"][0], a, a)["status"] == "contained"

    profiles["profiles"][0]["version"] = "private_marker"
    with pytest.raises(kumosql.KumoSQLError) as exc:
        kumosql.containment(profiles, a, b)
    assert exc.value.kind == "bad_input"
    assert "private_marker" not in str(exc.value)


def test_containment_values() -> None:
    compare = kumosql.containment_values
    assert compare({"EU"}, {"EU", "US"}, a_complete=True, b_complete=True)["status"] == "contained"
    assert compare(["EU"], ["EU"])["status"] == "unknown"
    assert compare([1], ["1"], a_complete=True, b_complete=True)["comparison"] == "none"
    missing = compare(["FR", None], ["EU"], a_nulls=2, b_complete=True)
    assert missing["status"] == "not_contained"
    assert missing["missing_examples"] == ["FR"]
    assert missing["nulls_in_a"] == 3


def test_containment_values_cli_parity(kumosql_bin: Path) -> None:
    data = {"a_values": [1, None], "b_values": [1.0], "a_complete": True, "a_nulls": 3}
    out = subprocess.run(
        [str(kumosql_bin), "containment", "--values"],
        input=json.dumps(data).encode(),
        capture_output=True,
        check=True,
    )
    assert_same_document(kumosql.containment_values(**data), out.stdout)


@pytest.mark.parametrize(
    "bad", [object(), float("nan"), "x" * (8 * 1024 * 1024)], ids=["object", "nan", "size"]
)
def test_containment_values_bad_input(bad: Any) -> None:
    with pytest.raises(kumosql.KumoSQLError) as exc:
        kumosql.containment_values(["private_marker", bad], [])
    assert exc.value.kind == "bad_input"
    assert "private_marker" not in str(exc.value)


def test_business_checks_from_a_mapping_equal_the_binary(kumosql_bin: Path) -> None:
    request = json.loads(BUSINESS.read_text(encoding="utf-8"))
    assert request["request"] == kumosql.BUSINESS_CHECKS_REQUEST
    out = subprocess.run(
        [str(kumosql_bin), "business-checks", "-"],
        input=json.dumps(request).encode(),
        capture_output=True,
        check=True,
    )
    document = kumosql.business_checks(request)
    assert_same_document(document, out.stdout)
    assert document["executed"] is False
    assert [c["kind"] for c in document["checks"]] == [
        "join_match",
        "disjoint_keys",
        "period_overlap",
        "invoice_reconciliation",
    ]
    assert all(c["script"].endswith(c["sql"] + ";\n") for c in document["checks"])


def _business_request(**changes: Any) -> dict[str, Any]:
    request = json.loads(BUSINESS.read_text(encoding="utf-8"))
    request["checks"] = [dict(request["checks"][3], **changes)]
    return request


@pytest.mark.parametrize(
    "request_",
    [
        _business_request(tolerance=0.01),
        _business_request(tolerance="-1 private_marker"),
        _business_request(private_marker=True),
        _business_request(check="private_marker"),
        _business_request(headers=["private_marker", ["invoice_id"], "total_amount"]),
        _business_request(id="private_marker\n"),
        {"request": "kumosql/business-checks-request/v2", "checks": ["private_marker"]},
        {"request": kumosql.BUSINESS_CHECKS_REQUEST, "checks": [], "x": "private_marker"},
    ],
    ids=["number", "tolerance", "field", "kind", "positional", "id", "version", "root"],
)
def test_business_checks_refuse_without_repeating_input(
    kumosql_bin: Path, request_: dict[str, Any]
) -> None:
    with pytest.raises(kumosql.KumoSQLError) as exc:
        kumosql.business_checks(request_)
    assert exc.value.kind == "bad_input"
    assert "private_marker" not in str(exc.value)
    out = subprocess.run(
        [str(kumosql_bin), "business-checks", "-"],
        input=json.dumps(request_).encode(),
        capture_output=True,
    )
    assert out.returncode == 2
    assert json.loads(out.stdout)["error"] == {"kind": exc.value.kind, "message": exc.value.message}


def test_business_checks_inputs() -> None:
    with pytest.raises(TypeError):
        kumosql.business_checks(42)  # type: ignore[arg-type]
    with pytest.raises(kumosql.KumoSQLError) as exc:
        kumosql.business_checks({"request": kumosql.BUSINESS_CHECKS_REQUEST, "checks": [object()]})
    assert exc.value.kind == "bad_input"
    assert kumosql.business_checks(str(BUSINESS)) == kumosql.business_checks(BUSINESS)


# ---------------------------------------------------------------------------- versions


def _cargo_version(manifest: Path, table: str) -> str:
    text = manifest.read_text(encoding="utf-8")
    section = re.search(
        rf"^\[{re.escape(table)}\]\s*$(.*?)(?=^\[|\Z)", text, re.MULTILINE | re.DOTALL
    )
    assert section, f"{manifest} has no [{table}] table"
    version = re.search(r'^version\s*=\s*"([^"]+)"', section.group(1), re.MULTILINE)
    assert version, f"[{table}] of {manifest} has no version"
    return version.group(1)


def test_versions_match_the_workspace() -> None:
    workspace = _cargo_version(REPO / "Cargo.toml", "workspace.package")
    bindings = _cargo_version(BINDINGS / "Cargo.toml", "package")
    assert bindings == workspace, "bump bindings/python/Cargo.toml with the workspace version"
    assert kumosql.__version__ == workspace
    assert importlib.metadata.version("kumosql") == workspace


# ---------------------------------------------------------------------------- to_sqlx


def test_to_sqlx_returns_sqlx_files_with_config_blocks() -> None:
    doc = kumosql.to_sqlx(WORKBOOK)
    assert list(doc)[:4] == ["schema", "kumosql_version", "files", "warnings"]
    assert doc["schema"] == "kumosql/to-sqlx/v1"
    assert doc["files"]
    for file in doc["files"]:
        assert file["path"].startswith("definitions/") and file["path"].endswith(".sqlx")
        assert "config" in file["contents"]
    assert kumosql.to_sqlx(sql=WORKBOOK.read_bytes().decode("utf-8")) == doc


def test_to_sqlx_writes_no_files(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.chdir(tmp_path)
    kumosql.to_sqlx(WORKBOOK)
    assert list(tmp_path.iterdir()) == []


def test_to_sqlx_needs_exactly_one_input() -> None:
    with pytest.raises(TypeError):
        kumosql.to_sqlx()
    with pytest.raises(TypeError):
        kumosql.to_sqlx(WORKBOOK, sql="SELECT 1")


def test_to_sqlx_errors() -> None:
    with pytest.raises(kumosql.KumoSQLError) as caught:
        kumosql.to_sqlx(FIXTURES / "to_sqlx" / "no_such.sql")
    assert caught.value.kind == "not_found"
    assert "no_such.sql" in caught.value.message
    with pytest.raises(kumosql.KumoSQLError) as caught:
        kumosql.to_sqlx(FIXTURES / "to_sqlx" / "not_utf8.bin")
    assert caught.value.kind == "bad_input"

SCHEMAS = {
    "orders": {"fields": [{"name": "id", "type": "INT64"}, {"name": "amount", "type": "INT64"}]},
    "customers": {"fields": [{"name": "id", "type": "INT64"}]},
}


@pytest.mark.parametrize("sqlx", [False, True])
@pytest.mark.parametrize(("rule", "query"), [
    ("RF02", "SELECT amount FROM orders o JOIN customers c ON o.id = c.id"),
    ("ST09", "SELECT o.id FROM orders o JOIN customers c ON c.id = o.id"),
    ("AM04", "SELECT * FROM orders"),
    ("AM06", "SELECT id, amount FROM orders GROUP BY id, 2"),
    ("ST03", "WITH unused AS (SELECT 1 AS x) SELECT id FROM orders"),
    ("ST11", "SELECT o.id FROM orders o LEFT JOIN customers c ON o.id = c.id"),
    ("AM05", "SELECT o.id FROM orders o JOIN customers c ON o.id = c.id"),
    ("ST05", "SELECT o.id FROM orders o JOIN (SELECT id FROM customers) c ON o.id = c.id"),
])
def test_fix_sql(rule: str, query: str, sqlx: bool) -> None:
    prefix = "config { type: 'view' }\n"
    if sqlx:
        query = prefix + query.replace("orders", "${ref('orders')}").replace(
            "customers", "${ref('customers')}"
        )
    keys = {"customers": [["id"]]}
    result = kumosql.fix_sql(query, [rule], schema=SCHEMAS, unique_keys=keys)
    assert result["applied"] == [rule]
    assert result["changed"] and result["sql"] != query
    if sqlx:
        assert result["sql"].startswith(prefix)
        assert "${ref('orders')}" in result["sql"]
        assert "__sqlx" not in result["sql"].lower()
    assert not kumosql.fix_sql(result["sql"], [rule], schema=SCHEMAS, unique_keys=keys)["changed"]


def test_fix_missing_evidence_and_errors() -> None:
    sql = "SELECT amount FROM orders o LEFT JOIN customers c ON o.id = c.id"
    assert kumosql.fix_sql(sql, ["RF02", "ST11"])["sql"] == sql
    assert kumosql.fix_sql(sql, ["ST11"], schema=SCHEMAS)["sql"] == sql
    assert "o.amount" in kumosql.fix_sql(sql, ["rf02"], schema=SCHEMAS)["sql"]
    with pytest.raises(kumosql.KumoSQLError, match="unknown SQLFluff rule"):
        kumosql.fix_sql(sql, ["private_marker"])


def test_cube_plan_invalid_policy_is_private() -> None:
    with pytest.raises(kumosql.KumoSQLError) as exc:
        kumosql.cube_plan(
            PROOFS / "cube-plan-request.json",
            contracts=PROOFS / "cube-plan-contracts.yaml",
            policy="private_marker",
        )
    assert exc.value.kind == "bad_arguments"
    assert "private_marker" not in exc.value.message


def _semantic_config(tmp_path: Path) -> tuple[Path, Path]:
    """A project folder and a kumosql.yaml whose semantic paths are relative to it."""
    root = tmp_path / "work"
    (root / "semantic" / "models").mkdir(parents=True)
    (root / "semantic" / "specs").mkdir(parents=True)
    for model in CUBE_MODEL.iterdir():
        shutil.copy(model, root / "semantic" / "models" / model.name)
    shutil.copy(OUTPUT_SPEC, root / "semantic" / "specs" / "sales.yaml")
    (root / "semantic" / "specs" / "notes.yaml").write_text("title: not a spec\n", encoding="utf-8")
    shutil.copytree(DATAFORM, root / "dataform")
    config = root / "kumosql.yaml"
    config.write_text(
        "semantic:\n  models: semantic/models\n  output_specs: [semantic/specs]\n", encoding="utf-8"
    )
    return root, config


def _without_config(document: dict[str, Any]) -> dict[str, Any]:
    return {key: value for key, value in document.items() if key != "config"}


def test_semantic_config_fills_cube_plan_outputs_read_malloy_and_mcp_call(tmp_path: Path) -> None:
    root, config = _semantic_config(tmp_path)
    explicit = kumosql.cube_plan_outputs(OUTPUT_SPEC, model=CUBE_MODEL)
    assert _without_config(kumosql.cube_plan_outputs(config=config)) == _without_config(explicit)
    # a folder of specs, the model from the config
    folder = kumosql.cube_plan_outputs(root / "semantic" / "specs", config=config)
    assert _without_config(folder) == _without_config(explicit)
    assert explicit["semantic"]["measures_total"] > 0

    models = kumosql.read_malloy(CUBE_MODEL)
    assert _without_config(kumosql.read_malloy(config=config)) == _without_config(models)

    answer = kumosql.mcp_call(root / "dataform", "cube_plan", config=config)
    assert answer["tool"] == "cube_plan"
    assert answer["result"]["counts"]["measures_total"] > 0
    checked = kumosql.mcp_call(
        root / "dataform", "semantic_coverage", {"models": "../semantic/models"}, config=config
    )
    assert checked["result"]["counts"]["malloy_sources"] > 0


SEMANTIC_E2E = FIXTURES / "semantic_e2e"


def test_semantic_repository_contracts_and_plan_from_config() -> None:
    """A Dataform + Malloy semantic repository driven by its kumosql.yaml (semantic.contracts,
    semantic.logical_tables): contracts written against semantic source names resolve through the
    logical tables and the project's datasetSuffix."""
    config = SEMANTIC_E2E / "kumosql.yaml"
    fd = kumosql.mcp_call(SEMANTIC_E2E, "check_fd_contracts", {"max_bytes": 60000}, config=config)
    result = fd["result"]
    assert result["contracts_from"] == "semantic.contracts"
    assert result["logical_tables_from"] == "semantic.logical_tables"
    assert result["counts"]["contracts_checked"] == 3
    assert result["counts"]["resolved"] == 3
    assert result["counts"]["pick_deterministic"] == 1

    stand_ins = kumosql.mcp_call(
        SEMANTIC_E2E, "check_stand_ins", {"max_bytes": 60000}, config=config
    )["result"]
    assert stand_ins["counts"]["unresolved_tables"] == 0
    assert stand_ins["counts"]["non_compliant_consumers"] == 1
    excluded = [e["model"] for e in stand_ins["excluded_consumers"]]
    assert excluded == ["acme-retail.retail_e2e_dev.customers"]

    # plan_refactor takes the logical table names as an argument
    plan = kumosql.plan_refactor(
        SEMANTIC_E2E,
        ["auto"],
        admit="data",
        stand_ins=[SEMANTIC_E2E / "semantic" / "equivalences.yaml"],
        logical_tables=[SEMANTIC_E2E / "semantic" / "sources"],
        max_seconds=300,
    )
    stage = next(s for s in plan["stages"] if s["stage"] == "stand_ins")
    assert stage["included"] is True
    assert "definitions/reporting/region_sales.sqlx" in stage["changed_files"]
    assert plan["verified"] is True


def test_semantic_inputs_missing_without_config() -> None:
    with pytest.raises(kumosql.KumoSQLError) as exc:
        kumosql.read_malloy()
    assert exc.value.kind == "bad_arguments"
    assert "semantic.models" in exc.value.message
    with pytest.raises(kumosql.KumoSQLError) as exc:
        kumosql.cube_plan_outputs()
    assert exc.value.kind == "bad_arguments"
    with pytest.raises(kumosql.KumoSQLError) as exc:
        kumosql.mcp_call(DATAFORM, "cube_plan")
    assert "no output spec to plan" in exc.value.message


def test_cube_plan_cost_options(tmp_path: Path) -> None:
    stats = tmp_path / "orders.json"
    stats.write_text(
        json.dumps(
            {
                "tableReference": {"projectId": "acme", "datasetId": "shop", "tableId": "orders"},
                "numBytes": "2147483648",
                "numRows": "1000",
            }
        )
    )
    request = {
        "request": "kumosql/cube-plan-request/v1",
        "outputs": [
            {
                "id": "by_region",
                "fact": "shop.orders",
                "group_by": ["shop.orders.region_id"],
                "measures": [{"name": "n", "agg": "COUNT"}],
            }
        ],
    }
    plain = kumosql.cube_plan(request)
    assert "cost_estimate" not in plain
    priced = kumosql.cube_plan(request, stats=[stats], slot_ms_per_gb=1000.0)
    naive = priced["cost_estimate"]["naive"]
    assert naive["bytes"]["value"] == 2147483648
    assert naive["bytes"]["source"] == "stats"
    assert naive["slot_ms"]["value"] == 2000
    assert "usd_per_tb" in naive["money"]["missing"]
    with pytest.raises(TypeError):
        kumosql.cube_plan(request, stats=stats)  # type: ignore[arg-type]


def test_assertions_hint_when_documents_hold_no_keys_blocks() -> None:
    project = FIXTURES / "assertions" / "project"
    doc = kumosql.assertions(project, documented_keys=[FIXTURES / "assertions" / "docs_no_keys"])
    assert [h["code"] for h in doc["hints"]] == ["no_documented_keys"]
    assert doc["hints"][0]["files_scanned"] == 3
    with_keys = kumosql.assertions(project, documented_keys=[FIXTURES / "assertions" / "docs"])
    assert "hints" not in with_keys
    assert "hints" not in kumosql.assertions(project)


def test_prove_writes_a_record_only_when_asked_and_minimize_takes_a_budget_and_cache(
    tmp_path: Path,
) -> None:
    left = "SELECT a, b FROM t GROUP BY a, b"
    right = "SELECT a, MAX(b) AS b FROM t GROUP BY a"
    plain = kumosql.prove(left, right)
    assert plain["record"]["schema"] == "kumosql/proof-record/v1"
    record = tmp_path / "proof.json"
    kumosql.prove(left, right, record=record)
    assert json.loads(record.read_text(encoding="utf-8"))["inputs"]["left_sql"] == left
    assert kumosql.replay(record)["verdict"] in ("still_holds", "invalidated")

    tables = {
        "paid": "SELECT order_id, amount FROM raw_orders WHERE status = 'paid'",
        "big": "SELECT order_id, amount FROM paid WHERE amount > 10 AND TRUE",
        "unused": "SELECT order_id FROM raw_orders",
    }
    cache = tmp_path / "proofs"
    cold = kumosql.minimize(tables, ["big"], work_budget=1_000_000, proof_cache=cache)
    warm = kumosql.minimize(tables, ["big"], work_budget=1_000_000, proof_cache=cache)
    assert cold["work_budget"] == 1_000_000
    assert warm["proof_cache"]["hits"] > 0
    assert warm["tables"] == cold["tables"]
    assert "proof_cache" not in kumosql.minimize(tables, ["big"])


def _project_with_inline_assertions(root: Path) -> Path:
    """A synthetic project: a staging view with inline assertions that a kept output aggregates."""
    project = root / "project"
    (project / "definitions").mkdir(parents=True)
    (project / "workflow_settings.yaml").write_text(
        "defaultProject: p\ndefaultDataset: shop_marts\n", encoding="utf-8"
    )
    (project / "definitions" / "events.sqlx").write_text(
        'config { type: "declaration", database: "p", schema: "shop", name: "events" }\n',
        encoding="utf-8",
    )
    (project / "definitions" / "stg_events.sqlx").write_text(
        'config {\n  type: "view",\n  assertions: { uniqueKey: ["event_id"], nonNull: ["user_id"],'
        ' rowConditions: ["event_ts IS NOT NULL"] }\n}\n'
        "SELECT event_id, user_id, event_ts FROM ${ref(\"events\")} WHERE kind = 'click'\n",
        encoding="utf-8",
    )
    (project / "definitions" / "daily_clicks.sqlx").write_text(
        'config { type: "table" }\n'
        'SELECT user_id, COUNT(*) AS clicks FROM ${ref("stg_events")} GROUP BY user_id\n',
        encoding="utf-8",
    )
    return project


def test_reduce_migrates_inline_assertions_only_when_asked(
    kumosql_bin: Path, tmp_path: Path
) -> None:
    project = _project_with_inline_assertions(tmp_path)
    plain = kumosql.reduce(project, ["daily_clicks"], max_seconds=60.0)
    assert plain["migrate_assertions"] is False
    assert plain["migrated_assertions"] == []
    assert all(r["model"] != "p.shop_marts.stg_events" for r in plain["removed"])

    moved = kumosql.reduce(project, ["daily_clicks"], max_seconds=60.0, migrate_assertions=True)
    assert moved["verified"] is True
    assert moved["migrate_assertions"] is True
    assert [e["check"]["kind"] for e in moved["migrated_assertions"]] == [
        "uniqueKey",
        "nonNull",
        "rowConditions",
    ]
    assert {e["target"]["kind"] for e in moved["migrated_assertions"]} == {"standalone"}
    assert all(e["reproved"] is True for e in moved["migrated_assertions"])
    # a dry run: the emitted assertion files are only in the patch
    assert not (project / "definitions" / "stg_events_assertions_uniqueKey_0.sqlx").exists()
    assert_same_document(
        moved,
        run_cli(
            kumosql_bin,
            ["reduce", project, "--keep", "daily_clicks", "--max-seconds", "60", "--migrate-assertions"],
        ).stdout,
    )

    strict = kumosql.reduce(
        project, ["daily_clicks"], keep_assertions="strict", migrate_assertions=True
    )
    assert strict["migrate_assertions"] is False
    assert strict["migrated_assertions"] == []


def _architectural_project(root: Path) -> tuple[Path, Path, Path]:
    """A synthetic project with a stand-in table, two rollups over one source, a repeated WITH
    table and an unused report; its schema; and a folder holding one stand-in contract."""
    project = root / "project"
    files = {
        "workflow_settings.yaml": "defaultProject: acme\ndefaultDataset: analytics\n",
        "definitions/sources/orders.sqlx": 'config { type: "declaration", schema: "shop", name: "orders" }\n',
        "definitions/sources/customers.sqlx": 'config { type: "declaration", schema: "shop", name: "customers" }\n',
        "definitions/sources/events.sqlx": 'config { type: "declaration", schema: "shop", name: "events" }\n',
        "definitions/marts/sales_by_store.sqlx": 'config { type: "table" }\nSELECT store_id, SUM(amount) AS net_sales\n'
        'FROM ${ref("shop", "orders")}\nGROUP BY store_id\n',
        "definitions/marts/sales_by_customer.sqlx": 'config { type: "table" }\nSELECT customer_id, SUM(amount) AS net_sales\n'
        'FROM ${ref("shop", "orders")}\nGROUP BY customer_id\n',
        "definitions/staging/stg_payments.sqlx": 'config { type: "view" }\n'
        "SELECT order_id, amount FROM ${ref(\"shop\", \"events\")} WHERE kind = 'payment'\n",
        "definitions/legacy/legacy_order_totals.sqlx": 'config { type: "table" }\n'
        'SELECT order_id, SUM(amount) AS total FROM ${ref("stg_payments")} GROUP BY order_id\n',
        "definitions/core/order_totals.sqlx": 'config { type: "table" }\n'
        'SELECT order_id, amount AS order_total FROM ${ref("shop", "orders")}\n',
        "definitions/marts/big_orders.sqlx": 'config { type: "table" }\n'
        'SELECT t.order_id, t.total FROM ${ref("legacy_order_totals")} AS t WHERE t.total > 100\n',
        "definitions/marts/unused_report.sqlx": 'config { type: "view" }\n'
        'SELECT customer_id FROM ${ref("shop", "customers")}\n',
    }
    for path, text in files.items():
        (project / path).parent.mkdir(parents=True, exist_ok=True)
        (project / path).write_text(text, encoding="utf-8")
    schema = root / "schema.json"
    int64 = lambda *names: [{"name": n, "type": "INT64"} for n in names]  # noqa: E731
    schema.write_text(
        json.dumps(
            {
                "acme.shop.orders": {
                    "fields": int64("order_id", "customer_id", "store_id", "amount")
                    + [{"name": "status", "type": "STRING"}]
                },
                "acme.shop.customers": {
                    "fields": int64("customer_id") + [{"name": "segment", "type": "STRING"}]
                },
                "acme.shop.events": {
                    "fields": int64("event_id", "order_id", "amount")
                    + [{"name": "kind", "type": "STRING"}]
                },
            }
        ),
        encoding="utf-8",
    )
    contracts = root / "stand_ins"
    contracts.mkdir()
    (contracts / "order_totals.yaml").write_text(
        "schema: kumosql/stand-in/v1\nid: order-totals\nstand_in: analytics.legacy_order_totals\n"
        "canonical: analytics.order_totals\nmode: equivalent\nkey_coverage: exact\nkeys: [order_id]\n"
        "column_map:\n  - stand_in: total\n    canonical: order_total\n",
        encoding="utf-8",
    )
    return project, schema, contracts


def test_plan_refactor_matches_the_binary_and_its_plan_round_trips_through_apply_plan(
    kumosql_bin: Path, tmp_path: Path
) -> None:
    project, schema, contracts = _architectural_project(tmp_path)
    before = {p: p.read_bytes() for p in project.rglob("*") if p.is_file()}
    keep = ["sales_by_store", "sales_by_customer", "big_orders"]
    planned = kumosql.plan_refactor(
        project, keep, schema=schema, stand_ins=[contracts], admit="universal,data"
    )
    assert planned["schema"] == "kumosql/plan-refactor/v1"
    assert planned["applied"] is False
    assert planned["verified"] is True
    assert [(s["stage"], s["included"]) for s in planned["stages"]] == [
        ("stand_ins", True),
        ("cube_plan", True),
        ("shared_models", False),
        ("dead_upstream", True),
    ]
    assert planned["plan"]["schema"] == "kumosql/plan/v1"
    assert any(a.startswith("stand-in contract order-totals") for a in planned["assumptions"])
    # a dry run
    assert {p: p.read_bytes() for p in project.rglob("*") if p.is_file()} == before
    args: list[Any] = ["plan-refactor", project, "--schema", schema, "--stand-ins", contracts]
    for name in keep:
        args += ["--keep", name]
    assert_same_document(planned, run_cli(kumosql_bin, [*args, "--admit", "universal,data"]).stdout)

    applied = kumosql.apply_plan(project, planned["plan"], schema=schema, admit="universal,data")
    for key in ("verified", "verdict", "outputs", "assumptions", "files", "changed_files", "diff", "steps"):
        assert applied[key] == planned[key], key
    assert applied["applied"] is False
    assert {p: p.read_bytes() for p in project.rglob("*") if p.is_file()} == before

    # without data admission the contract is refused with its check query
    refused = kumosql.plan_refactor(project, keep, schema=schema, stand_ins=[contracts])
    assert refused["stages"][0]["included"] is False
    assert refused["stand_in_checks"][0]["reasons"][0]["code"] == "data_not_admitted"


def test_a_spent_max_seconds_budget_gives_a_partial_plan_and_writes_nothing(
    kumosql_bin: Path, tmp_path: Path
) -> None:
    project, schema, contracts = _architectural_project(tmp_path)
    before = {p: p.read_bytes() for p in project.rglob("*") if p.is_file()}
    keep = ["sales_by_store", "sales_by_customer", "big_orders"]
    # a budget gone before the first stage starts: one deadline for the whole run
    planned = kumosql.plan_refactor(project, keep, schema=schema, max_seconds=0.001)
    assert planned["budget_exhausted"] is True
    assert planned["skipped_stages"] == ["cube_plan", "shared_models", "dead_upstream"]
    assert planned["plan"] is None
    assert all(
        s["reason"] in ("budget_exhausted", "no_input") for s in planned["stages"]
    ), planned["stages"]
    plan = {
        "schema": "kumosql/plan/v1",
        "keep": keep,
        "steps": [{"op": "reduce", "rewrite": False, "factor": False}],
    }
    applied = kumosql.apply_plan(project, plan, schema=schema, max_seconds=0.001, write=True)
    assert applied["budget_exhausted"] is True
    assert applied["skipped_steps"] == [1]
    assert applied["steps"][0]["status"] == "skipped"
    assert applied["applied"] is False
    assert {p: p.read_bytes() for p in project.rglob("*") if p.is_file()} == before
    # with time to spare neither field is there
    roomy = kumosql.plan_refactor(project, keep, schema=schema, max_seconds=3600)
    assert "budget_exhausted" not in roomy and "skipped_stages" not in roomy


def _project_with_a_stand_in(tmp_path: Path) -> tuple[Path, Path]:
    """A synthetic ``shop`` project whose ``mart_revenue`` reads the stand-in
    ``legacy_orders_mart`` that a ``kumosql/stand-in/v1`` contract maps onto
    ``canonical_orders``, and the folder holding that contract."""
    project = tmp_path / "stand_in_project"
    (project / "definitions" / "sources").mkdir(parents=True)
    (project / "workflow_settings.yaml").write_text(
        "defaultProject: p\ndefaultDataset: d\n", encoding="utf-8"
    )
    for name in ("orders", "events"):
        (project / "definitions" / "sources" / f"{name}.sqlx").write_text(
            f'config {{ type: "declaration", database: "p", schema: "shop", name: "{name}" }}\n',
            encoding="utf-8",
        )
    models = {
        "stg_legacy_orders": 'config { type: "view" }\n'
        "SELECT line_id, order_id AS ord_id, amount AS gross_amt, region\n"
        "FROM ${ref(\"orders\")}\nWHERE status = 'paid'\n",
        "legacy_orders_mart": 'config { type: "table" }\n'
        "SELECT line_id, ord_id, gross_amt, region\nFROM ${ref(\"stg_legacy_orders\")}\n",
        "canonical_orders": 'config { type: "table" }\n'
        "SELECT line_id, order_id, amount AS total_amount, region\n"
        "FROM ${ref(\"events\")}\nWHERE event_type = 'order'\n",
        "mart_revenue": 'config { type: "table" }\n'
        "SELECT ord_id, SUM(gross_amt) AS revenue\n"
        "FROM ${ref(\"legacy_orders_mart\")}\nGROUP BY ord_id\n",
        "customer_report": 'config { type: "table" }\n'
        "SELECT order_id, total_amount\nFROM ${ref(\"canonical_orders\")}\n",
    }
    for name, text in models.items():
        (project / "definitions" / f"{name}.sqlx").write_text(text, encoding="utf-8")
    contracts = tmp_path / "stand_in_contracts"
    contracts.mkdir()
    (contracts / "legacy_orders.json").write_text(
        json.dumps(
            {
                "schema": "kumosql/stand-in/v1",
                "id": "legacy_orders",
                "stand_in": "legacy_orders_mart",
                "canonical": "canonical_orders",
                "mode": "equivalent",
                "key_coverage": "exact",
                "keys": ["line_id"],
                "column_map": [
                    {"stand_in": "ord_id", "canonical": "order_id"},
                    {"stand_in": "gross_amt", "canonical": "total_amount"},
                    {"stand_in": "region", "canonical": "region"},
                ],
            }
        ),
        encoding="utf-8",
    )
    return project, contracts


def test_stand_ins_move_readers_only_with_data_admission(kumosql_bin: Path, tmp_path: Path) -> None:
    project, contracts = _project_with_a_stand_in(tmp_path)
    keep = ["mart_revenue", "customer_report"]
    with pytest.raises(TypeError):
        kumosql.reduce(project, keep, stand_ins=str(contracts))  # type: ignore[arg-type]

    refused = kumosql.reduce(project, keep, no_rewrite=True, stand_ins=[contracts])
    assert "stand_in_rewrites" not in refused
    assert [c["reasons"][0]["code"] for c in refused["stand_in_checks"]] == ["data_not_admitted"]
    assert refused["stand_in_checks"][0]["sql"]

    moved = kumosql.reduce(project, keep, no_rewrite=True, admit="data", stand_ins=[contracts])
    assert moved["verified"] is True
    assert [r["contract"] for r in moved["stand_in_rewrites"]] == ["legacy_orders"]
    removed = {r["model"] for r in moved["removed"]}
    assert {"p.d.legacy_orders_mart", "p.d.stg_legacy_orders"} <= removed
    assert_same_document(
        moved,
        run_cli(
            kumosql_bin,
            [
                "reduce", project, "--keep", "mart_revenue", "--keep", "customer_report",
                "--no-rewrite", "--admit", "data", "--stand-ins", contracts,
            ],
        ).stdout,
    )

    plan = {
        "schema": "kumosql/plan/v1",
        "steps": [{"op": "replace_stand_in"}, {"op": "reduce"}],
    }
    applied = kumosql.apply_plan(project, plan, keep=keep, admit="data", stand_ins=[contracts])
    assert [s["op"] for s in applied["steps"]] == ["replace_stand_in", "reduce"]
    assert applied["steps"][0]["detail"]["stand_in_rewrites"]
    assert [r["contract"] for r in applied["stand_in_rewrites"]] == ["legacy_orders"]
    assert applied["verdict"] == "proven_with_assumptions"
    not_applied = kumosql.apply_plan(project, plan, keep=keep, stand_ins=[contracts])
    assert not_applied["steps"][0]["status"] == "not_applied"

    # verify proves a head whose reader already reads the canonical table, through the contract
    head = tmp_path / "head"
    shutil.copytree(project, head)
    (head / "definitions" / "mart_revenue.sqlx").write_text(
        'config { type: "table" }\n'
        "SELECT order_id AS ord_id, SUM(total_amount) AS revenue\n"
        'FROM ${ref("canonical_orders")}\nGROUP BY order_id\n',
        encoding="utf-8",
    )
    verified = kumosql.verify(project, head, ["mart_revenue"], admit="data", stand_ins=[contracts])
    assert verified["verified"] is True
    assert verified["outputs"][0]["label"] == "proven_with_assumptions"


def test_reduce_takes_a_usage_export_as_its_only_keep_root(tmp_path: Path) -> None:
    usage = tmp_path / "views.csv"
    usage.write_text("table_name,query_count\ncore.sales_daily,3\n", encoding="utf-8")
    reduced = kumosql.reduce(PARITY_PROJECT, usage=[usage], no_rewrite=True, schema=PARITY_SCHEMA)
    assert reduced["keep_set"]["explicit"] == []
    assert [k.split(".")[-1] for k in reduced["keep_set"]["auto_roots"]["usage_exports"]] == [
        "sales_daily"
    ]
    assert any(r["model"].endswith("unused_copy") for r in reduced["removed"])

    # no keep root at all is a typed error that names the inputs that would do
    with pytest.raises(kumosql.KumoSQLError) as caught:
        kumosql.reduce(PARITY_PROJECT)
    assert caught.value.kind == "bad_arguments"
    assert "--usage" in caught.value.message and "--keep-file" in caught.value.message

    # a keep file of the wrong shape names the accepted fields
    keep_file = tmp_path / "keep.json"
    keep_file.write_text('{"keep": ["sales_daily"]}', encoding="utf-8")
    with pytest.raises(kumosql.KumoSQLError) as caught:
        kumosql.reduce(PARITY_PROJECT, keep_file=keep_file)
    assert "`auto_roots.{no_readers,usage_exports,protected}`" in caught.value.message


def test_sql_size_cap_is_reported_and_every_rejection_is_counted() -> None:
    default = kumosql.minimize(PARITY_TABLES, ["sales_daily"], schema=PARITY_SCHEMA)
    assert default["max_sql_bytes"] == 200000
    assert default["rejections"]["total"] == default["rejected"]
    tight = kumosql.minimize(
        PARITY_TABLES, ["sales_daily"], max_sql_bytes=10, schema=PARITY_SCHEMA
    )
    assert tight["max_sql_bytes"] == 10
    assert tight["moves"] == []
    assert tight["rejections"] == {
        "total": tight["rejected"],
        "by_reason": [{"code": "sql_too_large", "count": tight["rejected"]}],
    }
    reduced = kumosql.reduce(
        PARITY_PROJECT, ["sales_daily"], max_sql_bytes=20, schema=PARITY_SCHEMA
    )
    assert reduced["max_sql_bytes"] == 20
    assert reduced["rejections"]["total"] == reduced["rejected"]


@pytest.mark.parametrize("bad", [0, -1, 67108865, 2**70])
def test_sql_size_cap_out_of_range_is_a_typed_input_error(bad: int) -> None:
    for call in (
        lambda: kumosql.minimize(
            PARITY_TABLES, ["sales_daily"], max_sql_bytes=bad, schema=PARITY_SCHEMA
        ),
        lambda: kumosql.reduce(
            PARITY_PROJECT, ["sales_daily"], max_sql_bytes=bad, schema=PARITY_SCHEMA
        ),
    ):
        with pytest.raises(kumosql.KumoSQLError) as caught:
            call()
        assert caught.value.kind == "bad_arguments"
        assert "--max-sql-bytes" in caught.value.message
    with pytest.raises(TypeError):
        kumosql.minimize(PARITY_TABLES, ["sales_daily"], max_sql_bytes="10")  # type: ignore[arg-type]


def test_minimize_takes_a_compiled_graph_and_matches_the_binary(
    kumosql_bin: Path, tmp_path: Path
) -> None:
    def target(schema: str, name: str) -> dict[str, str]:
        return {"database": "acme", "schema": schema, "name": name}

    graph = {
        "tables": [
            {
                "type": "view",
                "target": target("core", "stage"),
                "fileName": "definitions/stage.sqlx",
                "query": "SELECT id, amount FROM `acme.raw.orders`",
                "dependencyTargets": [target("raw", "orders")],
            }
        ],
        "declarations": [{"target": target("raw", "orders"), "fileName": "definitions/orders.sqlx"}],
    }
    graph_path = tmp_path / "graph.json"
    graph_path.write_text(json.dumps(graph), encoding="utf-8")
    tables = {
        "mid": "SELECT * FROM acme.core.stage WHERE amount > 0",
        "report": "SELECT * FROM mid",
    }
    tables_path = tmp_path / "tables.json"
    tables_path.write_text(json.dumps(tables), encoding="utf-8")

    without = kumosql.minimize(tables, ["report"])
    assert without["moves"] == []
    assert without["column_sources"] == {"declared": 0, "compiled": 0, "inferred": 0, "unknown": 1}
    with_graph = kumosql.minimize(tables, ["report"], compiled=graph_path)
    assert with_graph["moves"] == ["fold mid into report"]
    assert with_graph["column_sources"] == {
        "declared": 0,
        "compiled": 1,
        "inferred": 0,
        "unknown": 0,
    }
    out = run_cli(
        kumosql_bin, ["minimize", tables_path, "--protect", "report", "--compiled", graph_path]
    )
    assert out.returncode == 0, out.stderr
    assert_same_document(with_graph, out.stdout)


STABLE_QUERY = (
    "CURRENT_DATE/CURRENT_TIMESTAMP-style calls return the same value in both queries"
    " (evaluated at the same time)"
)


def test_admit_execution_lets_minimize_rely_on_stable_calls_and_matches_the_binary(
    kumosql_bin: Path, tmp_path: Path
) -> None:
    tables = {
        "recent": (
            "SELECT order_id, amount, CURRENT_TIMESTAMP() AS seen_at"
            " FROM shop.orders WHERE amount > 0"
        ),
        "report": "SELECT order_id, seen_at FROM recent",
    }
    strict = kumosql.minimize(tables, ["report"], admit="universal")
    assert strict["moves"] == []
    admitted = kumosql.minimize(tables, ["report"], admit="universal,execution")
    assert admitted["moves"]
    assert STABLE_QUERY in admitted["proofs"]["report"]["assumptions"]
    # a column or literal that only spells a volatile word pins nothing
    seeded = {
        "seeded": (
            "SELECT order_id AS rand_seed, customer_id AS current_date_key,"
            " 'RAND()' AS label FROM shop.orders WHERE amount > 0"
        ),
        "report": "SELECT rand_seed, current_date_key, label FROM seeded",
    }
    assert kumosql.minimize(seeded, ["report"], admit="universal")["moves"]
    for bad in ("user", "nonsense"):
        with pytest.raises(kumosql.KumoSQLError) as caught:
            kumosql.minimize(tables, ["report"], admit=bad)
        assert caught.value.kind == "bad_arguments"
    tables_path = tmp_path / "tables.json"
    tables_path.write_text(json.dumps(tables), encoding="utf-8")
    out = run_cli(
        kumosql_bin,
        ["minimize", tables_path, "--protect", "report", "--admit", "universal,execution"],
    )
    assert out.returncode == 0, out.stderr
    assert_same_document(admitted, out.stdout)


def _orders_project(root: Path) -> Path:
    """`stg_orders` states three inline checks and a standalone assertion reads it; `report`
    aggregates its rows; `dated` stamps the rows of `stg_dates` with CURRENT_DATE()."""
    files = {
        "workflow_settings.yaml": "defaultProject: p\ndefaultDataset: shop\n",
        "definitions/orders.sqlx": (
            'config { type: "declaration", database: "p", schema: "raw", name: "orders" }\n'
        ),
        "definitions/stg_orders.sqlx": (
            'config {\n  type: "view",\n  assertions: {\n    uniqueKey: ["order_id"],\n'
            '    nonNull: ["order_id"],\n    rowConditions: ["amount >= 0"]\n  }\n}\n'
            "SELECT order_id, customer_id, amount FROM ${ref(\"orders\")} WHERE status = 'paid'\n"
        ),
        "definitions/report.sqlx": (
            'config { type: "table" }\nSELECT customer_id, SUM(amount) AS total'
            ' FROM ${ref("stg_orders")} GROUP BY customer_id\n'
        ),
        "definitions/paid_positive.sqlx": (
            'config { type: "assertion" }\n'
            'SELECT order_id FROM ${ref("stg_orders")} WHERE amount < 0\n'
        ),
        "definitions/stg_dates.sqlx": (
            'config { type: "view" }\n'
            "SELECT order_id, amount FROM ${ref(\"orders\")} WHERE status = 'paid'\n"
        ),
        "definitions/dated.sqlx": (
            'config { type: "table" }\nSELECT order_id, amount, CURRENT_DATE() AS as_of'
            ' FROM ${ref("stg_dates")}\n'
        ),
    }
    for rel, text in files.items():
        path = root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
    return root


def test_consolidate_admits_execution_and_migrates_assertions(
    kumosql_bin: Path, tmp_path: Path
) -> None:
    project = _orders_project(tmp_path / "project")
    refused = kumosql.consolidate(project, ["stg_dates"], "dated", admit="universal")
    assert refused["status"] == "unknown"
    admitted = kumosql.consolidate(
        project, ["stg_dates"], "dated", admit="universal,execution"
    )
    assert admitted["status"] == "equivalent"
    assert any(r["code"] == "authorized_premise" for r in admitted["admission"]["reasons"])
    out = run_cli(
        kumosql_bin,
        ["--no-config", "consolidate", project, "--table", "stg_dates", "--target", "dated",
         "--admit", "universal,execution"],
    )
    assert out.returncode == 0, out.stderr
    assert_same_document(admitted, out.stdout)

    plain = kumosql.consolidate(project, ["stg_orders"], "report", admit="universal")
    assert plain["assertion_readers"][0]["status"] == "dropped"
    assert len(plain["dropped_assertions"]) == 3
    assert "migrate_assertions" not in plain
    migrated = kumosql.consolidate(
        project, ["stg_orders"], "report", admit="universal", migrate_assertions=True
    )
    assert migrated["migrate_assertions"] is True
    assert migrated["assertion_readers"][0]["status"] == "migrated"
    assert [f["path"] for f in migrated["assertion_files"]] == [
        "definitions/stg_orders_assertions_uniqueKey_0.sqlx",
        "definitions/stg_orders_assertions_rowConditions.sqlx",
    ]
    out = run_cli(
        kumosql_bin,
        ["--no-config", "consolidate", project, "--table", "stg_orders", "--target", "report",
         "--admit", "universal", "--migrate-assertions"],
    )
    assert out.returncode == 0, out.stderr
    assert_same_document(migrated, out.stdout)


def test_consolidate_usage_guard(kumosql_bin: Path, tmp_path: Path) -> None:
    project = _orders_project(tmp_path / "project")
    usage = tmp_path / "usage.csv"
    usage.write_text(
        "consumer,consumer_type,table,columns,last_seen,frequency\n"
        "Weekly board,bi_workbook,shop.stg_orders,amount,2026-11-12,42\n",
        encoding="utf-8",
    )
    with pytest.raises(kumosql.KumoSQLError) as caught:
        kumosql.consolidate(project, ["stg_orders"], "report", admit="universal", usage=[usage])
    assert caught.value.kind == "bad_input"
    assert "externally_consumed" in str(caught.value)
    allowed = kumosql.consolidate(
        project,
        ["stg_orders"],
        "report",
        admit="universal",
        usage=[usage],
        allow_delete=["stg_orders"],
    )
    assert allowed["externally_consumed"] == [
        {"model": "p.shop.stg_orders", "usage_exports": ["usage.csv"]}
    ]
    out = run_cli(
        kumosql_bin,
        ["--no-config", "consolidate", project, "--table", "stg_orders", "--target", "report",
         "--admit", "universal", "--usage", usage, "--allow-delete", "stg_orders"],
    )
    assert out.returncode == 0, out.stderr
    assert_same_document(allowed, out.stdout)
    loose: Any = kumosql.consolidate
    with pytest.raises(TypeError):
        loose(project, ["stg_orders"], "report", usage=str(usage))
    with pytest.raises(TypeError):
        loose(project, ["stg_orders"], "report", allow_delete="stg_orders")


def test_shared_models_near_duplicates_is_opt_in() -> None:
    plain = kumosql.shared_models(PARITY_PROJECT, min_nodes=1, schema=PARITY_SCHEMA)
    assert "near_duplicate_groups" not in plain
    near = kumosql.shared_models(
        PARITY_PROJECT, min_nodes=1, schema=PARITY_SCHEMA, near_duplicates=True
    )
    assert isinstance(near["near_duplicate_groups"], list)
    for group in near["near_duplicate_groups"]:
        # only a proven group carries SQL
        if group["status"] != "proven":
            assert group["shared_sql"] is None
            assert all(c["sql"] is None for c in group["callers"])


def test_flat_output_spec_reports_its_products() -> None:
    plan = kumosql.cube_plan_outputs(FLAT_SPEC, model=FLAT_MODEL)
    product = plan["semantic"]["products"][0]
    assert product["layout"] == "stacked"
    assert product["row_family_column"] == "row_family"
    assert [b["name"] for b in product["branches"]][:3] == ["ORDERS", "ORDERS_SHIPPED", "REFUNDS"]
    assert "UNION ALL" in product["sql"]
