"""Unsaved Malloy documents use the same reports and input errors as files."""

from pathlib import Path

import pytest

import kumosql

MODEL = """source: orders is bigquery.table('demo.ds.orders') extend {
  dimension: label is upper(name)
}
"""
RUN = """import "shared/orders.malloy"
run: orders -> { aggregate: n is count() }
"""
SQL = "SELECT COUNT(*) AS n FROM demo.ds.orders"


def test_two_buffers_match_files(tmp_path: Path) -> None:
    (tmp_path / "shared").mkdir()
    (tmp_path / "shared/orders.malloy").write_text(MODEL, encoding="utf-8")
    run = tmp_path / "main.malloy"
    run.write_text(RUN, encoding="utf-8")
    buffers = {"shared/orders.malloy": MODEL}
    assert kumosql.read_malloy_text(RUN, buffers=buffers) == kumosql.read_malloy(tmp_path)
    paths = ["label", "name"]
    fields = kumosql.resolve_fields_text(RUN, "orders", paths, buffers=buffers)
    assert fields == kumosql.resolve_fields(tmp_path, "orders", paths)
    assert [r["status"] for r in fields["results"]] == ["ok", "unverified"]
    report = kumosql.serve_text(RUN, "order_counts", buffers=buffers, target_sql=SQL)
    assert report == kumosql.serve(run, "order_counts", target_sql=SQL)
    assert report["runs"][0]["status"] == "compiled"
    assert report["columns"]["target_columns"] == ["n"]


def test_missing_import_and_proof() -> None:
    report = kumosql.serve_text(RUN, "order_counts", buffers={"unused.malloy": MODEL})
    assert report["unknown"]
    assert report["runs"][0]["status"] != "compiled"
    text = MODEL + "run: orders -> { aggregate: n is count() }"
    report = kumosql.serve_text(text, "order_counts", equivalence=True)
    assert report["equivalence"]["status"] == "unknown"


def test_errors_match_file_mode(tmp_path: Path) -> None:
    with pytest.raises(kumosql.KumoSQLError) as file:
        kumosql.resolve_fields(tmp_path, "orders", [])
    with pytest.raises(kumosql.KumoSQLError) as memory:
        kumosql.resolve_fields_text(MODEL, "orders", [])
    assert memory.value.kind == file.value.kind == "bad_arguments"
    assert memory.value.message == file.value.message
    with pytest.raises(kumosql.KumoSQLError) as oversized:
        kumosql.serve_text("é" * 500_001, "order_counts")
    assert oversized.value.kind == "bad_input"
    with pytest.raises(kumosql.KumoSQLError) as duplicate:
        kumosql.read_malloy_text(MODEL, buffers={"main.malloy": "private_input"})
    assert "private_input" not in duplicate.value.message
