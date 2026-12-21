"""Tests for ``kumosql.suggest_tests`` and ``plan_refactor(..., suggest_tests=True)``."""

from __future__ import annotations

import json
from pathlib import Path

import kumosql


def _routes_project(tmp_path: Path) -> tuple[Path, Path]:
    project = tmp_path / "project"
    files = {
        "workflow_settings.yaml": "defaultProject: p\ndefaultDataset: d\n",
        "definitions/sources/legacy_raw_routes.sqlx": (
            'config { type: "declaration", schema: "legacy_raw", name: "routes", '
            'columns: { route_id: "INT64", origin: "STRING", destination: "STRING", '
            'distance_km: "FLOAT64", updated_at: "TIMESTAMP" } }\n'
        ),
        "definitions/sources/curated_raw_routes.sqlx": (
            'config { type: "declaration", schema: "curated_raw", name: "routes", '
            'columns: { route_id: "INT64", origin: "STRING", destination: "STRING", '
            'distance_km: "FLOAT64", updated_at: "TIMESTAMP", region: "STRING" } }\n'
        ),
        "definitions/legacy_route_stats.sqlx": (
            'config { type: "table" }\n'
            'SELECT origin, COUNT(*) AS n, SUM(distance_km) AS km '
            'FROM ${ref("legacy_raw", "routes")} GROUP BY origin\n'
        ),
        "definitions/route_stats.sqlx": (
            'config { type: "table" }\n'
            'SELECT origin, COUNT(*) AS n, SUM(distance_km) AS km '
            'FROM ${ref("curated_raw", "routes")} GROUP BY origin\n'
        ),
        "definitions/legacy_long_routes.sqlx": (
            'config { type: "table" }\n'
            'SELECT route_id, origin, destination, distance_km '
            'FROM ${ref("legacy_raw", "routes")} WHERE distance_km > 500\n'
        ),
        "definitions/long_routes.sqlx": (
            'config { type: "table" }\n'
            'SELECT route_id, origin, destination, distance_km '
            'FROM ${ref("curated_raw", "routes")} WHERE distance_km > 500 AND origin <> destination\n'
        ),
        "definitions/dashboard_feed.sqlx": (
            'config { type: "view" }\n'
            'SELECT s.origin, s.km, l.route_id '
            'FROM ${ref("legacy_route_stats")} AS s '
            'JOIN ${ref("legacy_long_routes")} AS l ON l.origin = s.origin\n'
        ),
    }
    for rel, text in files.items():
        target = project / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text, encoding="utf-8")
    schema = tmp_path / "schema.json"
    schema.write_text(
        json.dumps(
            {
                "p.legacy_raw.routes": {
                    "fields": [
                        {"name": "route_id", "type": "INT64"},
                        {"name": "origin", "type": "STRING"},
                        {"name": "destination", "type": "STRING"},
                        {"name": "distance_km", "type": "FLOAT64"},
                        {"name": "updated_at", "type": "TIMESTAMP"},
                    ]
                },
                "p.curated_raw.routes": {
                    "unique_keys": [["route_id"]],
                    "fields": [
                        {"name": "route_id", "type": "INT64"},
                        {"name": "origin", "type": "STRING"},
                        {"name": "destination", "type": "STRING"},
                        {"name": "distance_km", "type": "FLOAT64"},
                        {"name": "updated_at", "type": "TIMESTAMP"},
                        {"name": "region", "type": "STRING"},
                    ],
                },
            }
        ),
        encoding="utf-8",
    )
    return project, schema


def test_suggest_tests_discovers_stand_in_candidate(tmp_path: Path) -> None:
    project, schema = _routes_project(tmp_path)
    doc = kumosql.suggest_tests(project, schema=schema, min_nodes=4)
    assert doc["schema"] == "kumosql/suggest-tests/v1"
    assert doc["executed"] is False
    assert doc["recommendations"][0]["kind"] == "stand_in_candidate"
    assert doc["recommendations"][0]["draft_contract"]["schema"] == "kumosql/stand-in/v1"


def test_plan_refactor_suggest_tests_option(tmp_path: Path) -> None:
    project, schema = _routes_project(tmp_path)
    planned = kumosql.plan_refactor(
        project,
        ["dashboard_feed"],
        schema=schema,
        suggest_tests=True,
        suggest_tests_top=1,
    )
    assert planned["schema"] == "kumosql/plan-refactor/v1"
    assert planned["stages"][0]["reason"] == "no_input"
    suggested = planned["suggested_tests"]
    assert suggested["executed"] is False
    assert suggested["shown"] <= 1


def test_suggest_tests_wrapper_and_model_overlap(tmp_path: Path) -> None:
    project = tmp_path / "ws3_project"
    files = {
        "workflow_settings.yaml": "defaultProject: p\ndefaultDataset: d\n",
        "definitions/sources/raw_routes.sqlx": (
            'config { type: "declaration", schema: "raw_ops", name: "routes", '
            'columns: { route_id: "INT64", origin: "STRING", dest: "STRING", '
            'service_date: "DATE", active: "BOOL" } }\n'
        ),
        "definitions/sources/cal_legacy.sqlx": (
            'config { type: "declaration", schema: "raw", name: "calendar_legacy", '
            'columns: { cal_date: "DATE", fiscal_week: "INT64" } }\n'
        ),
        "definitions/sources/cal_curated.sqlx": (
            'config { type: "declaration", schema: "curated", name: "calendar", '
            'columns: { cal_date: "DATE", fiscal_week: "INT64" } }\n'
        ),
        "definitions/stg_a_routes.sqlx": (
            'config { type: "table", schema: "stg_src", name: "routes" }\n'
            'SELECT route_id, origin, dest, service_date FROM ${ref("raw_ops", "routes")} WHERE active = TRUE\n'
        ),
        "definitions/stg_b_routes.sqlx": (
            'config { type: "view", schema: "stg_alt", name: "routes" }\n'
            'SELECT route_id, origin, dest, service_date FROM ${ref("raw_ops", "routes")} '
            'WHERE active = TRUE QUALIFY ROW_NUMBER() OVER (PARTITION BY route_id ORDER BY service_date DESC) = 1\n'
        ),
        "definitions/ops_route_base.sqlx": (
            'config { type: "table", schema: "ops", name: "route_base" }\n'
            'WITH base AS (SELECT r.route_id, r.origin, r.dest, r.service_date FROM ${ref("stg_src", "routes")} AS r)\n'
            'SELECT b.route_id, b.origin, b.dest, b.service_date, c.fiscal_week FROM base AS b '
            'LEFT JOIN ${ref("raw", "calendar_legacy")} AS c ON b.service_date = c.cal_date\n'
        ),
        "definitions/rpt_base_route.sqlx": (
            'config { type: "table", schema: "rpt", name: "base_route" }\n'
            'WITH base AS (SELECT r.route_id, r.origin, r.dest, r.service_date FROM ${ref("stg_alt", "routes")} AS r)\n'
            'SELECT b.route_id, b.origin, b.dest, b.service_date, c.fiscal_week FROM base AS b '
            'LEFT JOIN ${ref("curated", "calendar")} AS c ON b.service_date = c.cal_date\n'
        ),
    }
    for rel, text in files.items():
        target = project / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text, encoding="utf-8")

    doc = kumosql.suggest_tests(project, min_nodes=4)
    assert doc["schema"] == "kumosql/suggest-tests/v1"
    assert doc["executed"] is False
    recs = doc["recommendations"]
    assert any(
        r["kind"] == "stand_in_candidate"
        and r["evidence"]["stand_in"] == "p.stg_src.routes"
        and r["evidence"].get("relationship") == "wrapper_vs_root"
        for r in recs
    )
    overlaps = [r for r in recs if r["kind"] == "model_overlap_candidate"]
    assert overlaps
    assert overlaps[0]["evidence"]["hypothesis"] is True
    assert overlaps[0]["id"].startswith("mo-")
