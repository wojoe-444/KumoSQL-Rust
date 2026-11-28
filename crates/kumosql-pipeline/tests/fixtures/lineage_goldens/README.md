# Lineage goldens

Copied unchanged from the KumoSQL reference (`tests/fixtures/lineage_goldens`), which harvested them from:

* `datahub.json`: DataHub (Apache-2.0), `metadata-ingestion/tests/unit/sql_parsing/test_sqlglot_lineage.py` and its
  goldens, commit `8a117ba1f5331b4133976fae4d5a99e20c3b67da`. The goldens are sqlglot's output after review, so
  agreement with them is regression coverage of BigQuery shapes, not independent evidence.
* `openlineage.json`: OpenLineage (Apache-2.0), `integration/sql/impl/tests`, commit
  `7a84fd4d48aeed4d0e6f391e2b7fbc11c0ff4fd9`. These test a Rust parser (sqlparser-rs) that shares no code with
  sqlglot: the independent oracle.

Each case is one SQL text with its expected table reads/writes and column edges. `tests/lineage_goldens.rs` scores
KumoSQL-Rust against them the way the reference's `tools/lineage_goldens_bench.py` does.
