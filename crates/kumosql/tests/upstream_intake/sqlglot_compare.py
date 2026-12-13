"""Optional SQLGlot comparison for the SQLGlot intake review (development tooling only).

Runs the probes of the SQLGlot review (crates/kumosql/tests/fixtures/upstream_intake/reviews/
sqlglot-v30.35.0-v30.40.0.json) through a pinned SQLGlot in the BigQuery dialect and prints one
JSON object per probe: parse acceptance and the BigQuery text it prints, the optimizer's output,
qualified references, column lineage leaves and inferred types. Compare the output with the
KumoSQL observations in `sqlglot.rs` next to this file, which runs offline in `cargo test`.

    uv run --isolated --no-project --python 3.12 --with sqlglot==30.40.0 python -I sqlglot_compare.py
    uv run --isolated --no-project --python 3.12 --with sqlglot==30.35.0 python -I sqlglot_compare.py

30.40.0 is the end of the reviewed range, with every fix. 30.35.0 is its start, before any of
them, so the second command shows the defects the fixes removed. Any other version is refused.

The script reads nothing and writes only to standard output. It makes no network requests; `uv`
downloads the pinned SQLGlot once into its own cache. Every probe is synthetic SQL written for
KumoSQL-Rust; no caller SQL is involved. Ordinary builds and tests never run it.
"""

import json
import sys

VERSIONS = ("30.35.0", "30.40.0")

# Column types of the synthetic schema. A trailing "!" declares the column NOT NULL.
SCHEMA = {
    "shop": {
        "orders": {
            "order_id": "INT64",
            "customer_id": "INT64",
            "quantity": "INT64",
            "order_date": "DATE",
            "is_gift": "BOOL!",
        },
        "customers": {"customer_id": "INT64", "email": "STRING"},
        "refunds": {"order_id": "INT64", "amount": "INT64"},
        "events": {"payload": "JSON", "price": "NUMERIC", "day": "DATE"},
    },
}

# (candidate, kind, sql, extra). `optimize` runs the whole optimizer, `transpile` prints the
# BigQuery parse in another dialect, `lineage` traces the named output column, `type` prints the
# type of every projection after `annotate_types`, `nonnull` the NOT NULL mark of each projection.
PROBES = [
    # optimizer: tempting rewrites
    ("sqlglot-9349", "optimize",
     "SELECT order_id FROM shop.orders WHERE 5 >= quantity AND quantity < 5", None),
    ("sqlglot-9349", "optimize",
     "SELECT order_id FROM shop.orders WHERE 5 >= quantity OR quantity < 5", None),
    ("sqlglot-9403", "optimize",
     "SELECT order_date + (INTERVAL 1 MONTH + INTERVAL 1 MONTH) AS due FROM shop.orders", None),
    ("sqlglot-9403", "optimize",
     "SELECT DATE_ADD(DATE_ADD(order_date, INTERVAL 1 MONTH), INTERVAL 1 MONTH) AS due FROM shop.orders", None),
    ("sqlglot-9542", "optimize",
     "SELECT c.customer_id FROM shop.customers AS c LEFT JOIN shop.orders AS o "
     "ON o.customer_id = c.customer_id WHERE o.is_gift OR NOT o.is_gift", None),
    ("sqlglot-9542", "optimize",
     "SELECT c.customer_id FROM shop.customers AS c JOIN shop.orders AS o "
     "ON o.customer_id = c.customer_id WHERE o.is_gift OR NOT o.is_gift", None),
    ("sqlglot-9542", "nonnull",
     "SELECT o.is_gift AS a, p.is_gift AS b FROM shop.orders AS o LEFT JOIN shop.orders AS p ON TRUE", None),
    ("sqlglot-9314", "optimize",
     "SELECT o.order_id, o.order_id + (SELECT MAX(r.amount) FROM shop.refunds AS r) AS c, "
     "RANK() OVER (ORDER BY o.order_id) AS rk FROM shop.orders AS o", None),
    ("sqlglot-9314", "optimize",
     "SELECT o.order_id, (SELECT r.amount FROM shop.refunds AS r) AS refund, "
     "RANK() OVER (ORDER BY o.order_id) AS rk FROM shop.orders AS o", None),
    ("sqlglot-9518", "optimize",
     "SELECT (SELECT q.rn FROM shop.customers AS u WHERE u.customer_id = 1) AS n "
     "FROM (SELECT ROW_NUMBER() OVER (ORDER BY customer_id) AS rn FROM shop.customers) AS q", None),
    ("sqlglot-9355", "optimize",
     "SELECT s.r FROM (SELECT RAND() AS r FROM shop.orders) AS s WHERE s.r < 0.5", None),
    # syntax: acceptance, printing and reparse
    ("sqlglot-9566", "transpile",
     "SELECT a FROM (SELECT 1 AS x, 2 AS y) AS c(a, b)", "bigquery"),
    ("sqlglot-9501", "transpile",
     "SELECT CAST(NULL AS STRING) AS cat WHERE FALSE", "bigquery"),
    ("sqlglot-9483", "transpile",
     "SELECT DIV(7 - 1, 2) AS a, 12 * DIV(5, 2) AS b", "bigquery"),
    ("sqlglot-9483", "transpile",
     "SELECT DIV(7 - 1, 2) AS a, 12 * DIV(5, 2) AS b", "duckdb"),
    # name resolution and lineage
    ("sqlglot-9502", "lineage", "(SELECT order_id FROM shop.orders)", "order_id"),
    ("sqlglot-9502", "lineage",
     "((SELECT order_id FROM shop.orders)) ORDER BY (SELECT MAX(amount) FROM shop.refunds)", "order_id"),
    ("sqlglot-9502", "lineage",
     "(SELECT order_id FROM shop.orders) UNION ALL (SELECT order_id FROM shop.refunds)", "order_id"),
    ("sqlglot-9450", "qualify",
     "SELECT order_id FROM shop.orders WHERE customer_id IN UNNEST((SELECT ARRAY_AGG(customer_id) FROM shop.customers))", None),
    ("sqlglot-9426", "qualify",
     "SELECT * FROM shop.orders JOIN shop.refunds USING (order_id) "
     "JOIN shop.refunds AS later ON later.order_id = orders.quantity", None),
    # inferred types
    ("sqlglot-9348", "type", "SELECT payload.status AS a, payload['status'] AS b FROM shop.events", None),
    ("sqlglot-9423", "type", "SELECT price / 0.25 AS a, CAST(1 AS NUMERIC) / 0.264172 AS b FROM shop.events", None),
    ("sqlglot-9480", "optimize",
     "SELECT day FROM shop.events WHERE CAST(day AS DATETIME) < DATE '2024-01-31' + INTERVAL 12 HOUR", None),
]


def main() -> int:
    import sqlglot
    from sqlglot import exp
    from sqlglot.lineage import lineage
    from sqlglot.optimizer import optimize
    from sqlglot.optimizer.annotate_types import annotate_types
    from sqlglot.optimizer.qualify import qualify
    from sqlglot.schema import MappingSchema

    if sqlglot.__version__ not in VERSIONS:
        print(f"sqlglot {sqlglot.__version__} is not one of {VERSIONS}", file=sys.stderr)
        return 2

    mapping = {}
    for dataset, tables in SCHEMA.items():
        for table, columns in tables.items():
            cols = {}
            for name, ty in columns.items():
                cols[name] = exp.DataType.build(ty.rstrip("!"), dialect="bigquery",
                                                nullable=False if ty.endswith("!") else None)
            mapping.setdefault(dataset, {})[table] = cols
    schema = MappingSchema(mapping, dialect="bigquery")

    for candidate, kind, sql, extra in PROBES:
        row = {"sqlglot": sqlglot.__version__, "candidate": candidate, "kind": kind, "sql": sql}
        try:
            tree = sqlglot.parse_one(sql, read="bigquery")
            if kind == "optimize":
                row["output"] = optimize(tree, schema=schema, dialect="bigquery").sql("bigquery")
            elif kind == "transpile":
                row["output"] = tree.sql(extra)
            elif kind == "qualify":
                row["output"] = qualify(tree, schema=schema, dialect="bigquery").sql("bigquery")
            elif kind == "lineage":
                node = lineage(extra, sql, schema=schema, dialect="bigquery")
                row["output"] = sorted(n.name for n in node.walk() if not n.downstream)
            elif kind == "type":
                typed = annotate_types(qualify(tree, schema=schema, dialect="bigquery"),
                                       schema=schema, dialect="bigquery")
                row["output"] = {s.alias_or_name: s.type.sql("bigquery") for s in typed.selects}
            elif kind == "nonnull":
                typed = annotate_types(qualify(tree, schema=schema, dialect="bigquery"),
                                       schema=schema, dialect="bigquery")
                row["output"] = {s.alias_or_name: bool(s.find(exp.Column).meta.get("nonnull"))
                                 for s in typed.selects}
        except Exception as e:  # report the refusal and go on
            row["error"] = f"{type(e).__name__}: {str(e).splitlines()[0][:200]}"
        print(json.dumps(row))
    return 0


if __name__ == "__main__":
    sys.exit(main())
