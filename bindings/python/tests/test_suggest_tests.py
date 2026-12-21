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
