# /// script
# requires-python = ">=3.10"
# dependencies = ["sqlglot==30.21.0"]
# ///
"""Optional SQLGlot baseline for the GoogleSQL type benchmark (development tooling only).

Reads the cases and catalogs the Rust benchmark exported, runs SQLGlot's `qualify` and
`annotate_types` (BigQuery dialect) on each case, and writes SQLGlot's output columns. The Rust
benchmark scores this file with the same rules as KumoSQL's own answers.

    uv run --isolated --python 3.12 sqlglot_types.py INPUT.json OUTPUT.json

The script reads INPUT.json, writes OUTPUT.json and nothing else. It makes no network requests;
`uv` downloads the pinned SQLGlot once into its own cache. It refuses any other SQLGlot version.
"""

import json
import platform
import sys
import time

PINNED = "30.21.0"


def main() -> int:
    if len(sys.argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    import sqlglot
    from sqlglot import exp
    from sqlglot.errors import OptimizeError, ParseError, TokenError
    from sqlglot.optimizer.annotate_types import annotate_types
    from sqlglot.optimizer.qualify import qualify
    from sqlglot.schema import MappingSchema

    if sqlglot.__version__ != PINNED:
        print(f"sqlglot {sqlglot.__version__} is not the pinned {PINNED}", file=sys.stderr)
        return 2

    with open(sys.argv[1], encoding="utf-8") as f:
        inputs = json.load(f)
    if inputs.get("sqlglot_version") != PINNED:
        print("the export names another sqlglot version", file=sys.stderr)
        return 2

    schemas = {}
    for stem, tables in inputs["schemas"].items():
        # GoogleSQL table names are case-insensitive, and qualify() lower-cases unquoted table
        # names in the BigQuery dialect, so the catalog is keyed in lower case. Two tables of one
        # file that differ only in case would collide: refuse rather than drop one silently.
        mapping = {}
        for table, columns in tables.items():
            key = table.lower()
            if key in mapping:
                print(f"{stem}: tables {table!r} and another differ only in case", file=sys.stderr)
                return 2
            mapping[key] = {col: (ty or "UNKNOWN") for col, ty in columns.items()}
        try:
            schemas[stem] = MappingSchema(mapping, dialect="bigquery")
        except Exception as e:  # a type text SQLGlot cannot read: fall back per column
            fallback = {}
            for table, columns in mapping.items():
                fallback[table] = {}
                for col, ty in columns.items():
                    try:
                        exp.DataType.build(ty, dialect="bigquery")
                        fallback[table][col] = ty
                    except Exception:
                        fallback[table][col] = "UNKNOWN"
            schemas[stem] = MappingSchema(fallback, dialect="bigquery")
            print(f"{stem}: schema fallback ({type(e).__name__})", file=sys.stderr)

    def error(status, e):
        return {
            "status": status,
            "error_class": type(e).__name__,
            "error": str(e).splitlines()[0][:300] if str(e) else "",
        }

    out = {}
    started = time.monotonic()
    for case in inputs["cases"]:
        schema = schemas[case["file"]]
        try:
            tree = sqlglot.parse_one(case["sql"], read="bigquery")
        except (ParseError, TokenError) as e:
            out[case["id"]] = error("unsupported", e)
            continue
        except Exception as e:
            out[case["id"]] = error("failed", e)
            continue
        if not isinstance(tree, exp.Query):
            out[case["id"]] = {
                "status": "unsupported",
                "error_class": "NotAQuery",
                "error": type(tree).__name__,
            }
            continue
        try:
            tree = qualify(tree, schema=schema, dialect="bigquery")
        except (OptimizeError, ParseError, TokenError) as e:
            out[case["id"]] = error("unsupported", e)
            continue
        except Exception as e:
            out[case["id"]] = error("failed", e)
            continue
        try:
            tree = annotate_types(tree, schema=schema, dialect="bigquery")
            selects = tree.selects
            if any(isinstance(s, exp.Star) or s.is_star for s in selects):
                columns = None
            else:
                columns = []
                for s in selects:
                    t = s.type
                    text = None
                    if t is not None and not t.is_type(exp.DataType.Type.UNKNOWN):
                        text = t.sql(dialect="bigquery")
                    columns.append({"name": s.alias_or_name or None, "type": text})
            out[case["id"]] = {"status": "ok", "columns": columns}
        except (OptimizeError, ParseError, TokenError) as e:
            out[case["id"]] = error("unsupported", e)
        except Exception as e:
            out[case["id"]] = error("failed", e)

    result = {
        "sqlglot_version": sqlglot.__version__,
        "python": platform.python_version(),
        "fixtures": inputs["fixtures"],
        "seconds": round(time.monotonic() - started, 1),
        "cases": out,
    }
    with open(sys.argv[2], "w", encoding="utf-8", newline="\n") as f:
        json.dump(result, f, indent=1, sort_keys=True)
        f.write("\n")
    print(f"{len(out)} cases in {result['seconds']} s", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
