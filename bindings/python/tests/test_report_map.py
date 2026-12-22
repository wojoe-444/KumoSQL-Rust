"""Tests for ``kumosql.report_map``."""

from __future__ import annotations

from pathlib import Path

import pytest

import kumosql

FIXTURE = (
    Path(__file__).resolve().parents[3]
    / "crates"
    / "kumosql-analysis"
    / "tests"
    / "fixtures"
    / "report_map"
)


def test_report_map_drafts_and_compares_every_report() -> None:
    for report in ("daily_sales", "web_traffic", "cash_movements", "regional_orders"):
        document = kumosql.report_map(
            FIXTURE, report, FIXTURE / "malloy", schema=FIXTURE / "schema.json"
        )
        assert document["schema"] == "kumosql/report-map/v1"
        assert document["executed"] is False
        assert document["draft"]["compiles"] is True, report
        assert document["reconciliation"]["sql"], report


def test_report_map_names_the_missing_schema_and_reads_the_configured_folder(
    tmp_path: Path,
) -> None:
    config = tmp_path / "kumosql.yaml"
    config.write_text(
        f"semantic:\n  models: '{(FIXTURE / 'malloy').as_posix()}'\n", encoding="utf-8"
    )
    document = kumosql.report_map(FIXTURE, "daily_sales", config=config)
    assert document["reconciliation"]["sql"] is None
    assert "--schema" in document["reconciliation"]["missing_input"]


def test_report_map_refuses_an_unknown_report() -> None:
    with pytest.raises(kumosql.KumoSQLError) as error:
        kumosql.report_map(FIXTURE, "nothing", FIXTURE / "malloy")
    assert error.value.kind == "bad_arguments"
