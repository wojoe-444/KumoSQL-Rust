"""Run the #314 corpus on the pinned DataFusion wheel and record typed results, plans and timings.

Usage (from the repository root; see ../README.md):

    uv run --project experiments/engine-trial/datafusion --locked python -I experiments/engine-trial/datafusion/run.py [--check] [--scale]

* default: write results/datafusion-55.0.0.json (outcomes and plans) and
  results/datafusion-timing.json (timings, which vary from run to run);
* --check: rerun and compare outcomes and plans with the recorded file, write nothing, exit 1 on
  a difference;
* --scale: also time the generated tables at 10^3 to 10^6 rows (results/scale-datafusion.json).

Everything is local: tables are built in memory from corpus/cases.json, no file or network is
read by a query, and the session is bounded to 2 partitions and a 1 GiB memory pool.
"""

import json
import math
import platform
import statistics
import sys
import time
from pathlib import Path

START = time.perf_counter()
import datafusion  # noqa: E402
import pyarrow as pa  # noqa: E402
from datafusion import RuntimeEnvBuilder, SessionConfig, SessionContext  # noqa: E402

IMPORTED = time.perf_counter()

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
RESULTS = ROOT / "results"
VERSION = datafusion.__version__
OUTCOMES = RESULTS / f"datafusion-{VERSION}.json"
PARTITIONS = 2
MEMORY = 1 << 30
REPEAT = 5

ARROW = {"INT64": pa.int64(), "FLOAT64": pa.float64(), "STRING": pa.string()}


def context():
    config = SessionConfig().with_target_partitions(PARTITIONS).with_information_schema(False)
    runtime = RuntimeEnvBuilder().with_greedy_memory_pool(MEMORY)
    return SessionContext(config, runtime)


def column_value(ty, v):
    if v is None:
        return None
    if ty == "FLOAT64":
        return float(v) if not isinstance(v, str) else float(v.replace("Infinity", "inf"))
    return v


def load(ctx, tables):
    for name, spec in tables.items():
        arrays, names = [], []
        for i, (col, ty) in enumerate(spec["columns"]):
            names.append(col)
            arrays.append(pa.array([column_value(ty, r[i]) for r in spec["rows"]], ARROW[ty]))
        ctx.register_record_batches(name, [pa.table(arrays, names=names).to_batches()])


def googlesql_type(t):
    if pa.types.is_int64(t):
        return "INT64"
    if pa.types.is_floating(t):
        return "FLOAT64" if t.bit_width == 64 else f"FLOAT{t.bit_width}"
    if pa.types.is_integer(t):
        return f"{'UINT' if pa.types.is_unsigned_integer(t) else 'INT'}{t.bit_width}"
    if pa.types.is_string(t) or pa.types.is_large_string(t) or pa.types.is_string_view(t):
        return "STRING"
    if pa.types.is_boolean(t):
        return "BOOL"
    return str(t)


def cell(ty, v):
    if v is None:
        return None
    if ty.startswith("FLOAT"):
        if math.isnan(v):
            return "NaN"
        if math.isinf(v):
            return "Infinity" if v > 0 else "-Infinity"
        return repr(float(v))
    if isinstance(v, (bool, int, str)):
        return v
    return {"other": str(v)}


def first_line(e):
    text = str(e).strip().splitlines()
    return (text[0] if text else type(e).__name__)[:240]


def run(ctx, sql):
    """One outcome: planning errors are refusals, errors while running are run-time errors."""
    try:
        df = ctx.sql(sql)
    except Exception as e:  # noqa: BLE001
        return {"outcome": "unsupported", "message": first_line(e)}
    try:
        table = df.to_arrow_table()
    except Exception as e:  # noqa: BLE001
        return {"outcome": "error", "message": first_line(e)}
    types = [googlesql_type(f.type) for f in table.schema]
    rows = [[cell(types[i], v) for i, v in enumerate(r.values())] for r in table.to_pylist()]
    return {
        "outcome": "rows",
        "columns": [{"name": f.name, "type": t} for f, t in zip(table.schema, types)],
        "rows": rows,
    }


def plan(ctx, sql):
    try:
        return ctx.sql(sql).optimized_logical_plan().display_indent()
    except Exception as e:  # noqa: BLE001
        return f"(no plan: {first_line(e)})"


def timing(ctx, sql, outcome):
    times = []
    for _ in range(REPEAT):
        t0 = time.perf_counter()
        try:
            ctx.sql(sql).to_arrow_table()
        except Exception:
            if outcome["outcome"] == "rows":
                raise
        else:
            if outcome["outcome"] != "rows":
                raise RuntimeError("A failed corpus query unexpectedly succeeded during timing")
        times.append((time.perf_counter() - t0) * 1000)
    return round(statistics.median(times), 3)


def corpus_run():
    corpus = json.loads((ROOT / "corpus" / "cases.json").read_text(encoding="utf-8"))
    t0 = time.perf_counter()
    ctx = context()
    created = time.perf_counter()
    load(ctx, corpus["tables"])
    loaded = time.perf_counter()
    cases, timings = {}, {}
    for case in corpus["cases"]:
        entry = {"sql": case["googlesql"], "literal": run(ctx, case["googlesql"])}
        timings[case["id"]] = {"literal_ms": timing(ctx, case["googlesql"], entry["literal"])}
        executed = case["googlesql"]
        if case.get("datafusion"):
            entry["spelled_sql"] = case["datafusion"]
            entry["spelled"] = run(ctx, case["datafusion"])
            timings[case["id"]]["spelled_ms"] = timing(ctx, case["datafusion"], entry["spelled"])
            executed = case["datafusion"]
        if case.get("plan"):
            entry["plan"] = plan(ctx, executed)
        cases[case["id"]] = entry
    outcomes = {
        "engine": "datafusion",
        "version": VERSION,
        "pyarrow": pa.__version__,
        "config": {"target_partitions": PARTITIONS, "memory_pool_bytes": MEMORY},
        "cases": cases,
    }
    timing_record = {
        "engine": "datafusion",
        "version": VERSION,
        "python": platform.python_version(),
        "platform": platform.platform(),
        "import_ms": round((IMPORTED - START) * 1000, 1),
        "context_ms": round((created - t0) * 1000, 2),
        "load_corpus_ms": round((loaded - created) * 1000, 2),
        "repeat": REPEAT,
        "cases": timings,
    }
    return outcomes, timing_record


# ------------------------------------------------------------------------------------- scale

SCALE_QUERIES = {
    "aggregate": "SELECT k, COUNT(*) AS n, SUM(v) AS s FROM big GROUP BY k",
    "join": "SELECT d.w, COUNT(*) AS n, SUM(b.v) AS s FROM big AS b JOIN dim AS d ON b.k = d.k GROUP BY d.w",
}


def big_rows(n):
    """The generated table: k = i mod 1000, v = (i * 7919) mod 10007 - 5003, for i in [0, n)."""
    return [i % 1000 for i in range(n)], [(i * 7919) % 10007 - 5003 for i in range(n)]


def checksum(table):
    rows = table.to_pylist()
    return {"rows": len(rows), "n": sum(r["n"] for r in rows), "s": sum(r["s"] for r in rows)}


def scale_run():
    out = []
    dim = pa.table([pa.array(range(1000), pa.int64()), pa.array([k % 7 for k in range(1000)], pa.int64())], names=["k", "w"])
    for n in (1_000, 10_000, 100_000, 1_000_000):
        ctx = context()
        t0 = time.perf_counter()
        k, v = big_rows(n)
        big = pa.table([pa.array(k, pa.int64()), pa.array(v, pa.int64())], names=["k", "v"])
        ctx.register_record_batches("big", [big.to_batches()])
        ctx.register_record_batches("dim", [dim.to_batches()])
        load_ms = (time.perf_counter() - t0) * 1000
        for name, sql in SCALE_QUERIES.items():
            times, result = [], None
            for _ in range(REPEAT):
                t1 = time.perf_counter()
                result = ctx.sql(sql).to_arrow_table()
                times.append((time.perf_counter() - t1) * 1000)
            out.append(
                {
                    "rows": n,
                    "query": name,
                    "load_ms": round(load_ms, 1),
                    "median_ms": round(statistics.median(times), 2),
                    "checksum": checksum(result),
                }
            )
            print(f"  scale {n:>9} {name:<9} {statistics.median(times):9.2f} ms", file=sys.stderr)
    return {
        "engine": "datafusion",
        "version": VERSION,
        "config": {"target_partitions": PARTITIONS, "memory_pool_bytes": MEMORY},
        "repeat": REPEAT,
        "queries": SCALE_QUERIES,
        "runs": out,
    }


def canonical(outcomes, ordered):
    """Preserve result order where specified. A window's order alone does not order the result."""

    def rows(o, in_order):
        if o.get("outcome") != "rows":
            return o
        fold = [
            ["0.0" if c == "-0.0" and o["columns"][i]["type"] == "FLOAT64" else c for i, c in enumerate(r)]
            for r in o["rows"]
        ]
        return {**o, "rows": fold if in_order else sorted(fold, key=json.dumps)}

    cases = {}
    for cid, entry in outcomes["cases"].items():
        cases[cid] = {k: rows(v, cid in ordered) if k in ("literal", "spelled") else v for k, v in entry.items()}
    return {**outcomes, "cases": cases}


def write(path, value):
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print(f"wrote {path.relative_to(ROOT)}", file=sys.stderr)


def main(argv):
    outcomes, timing_record = corpus_run()
    if "--check" in argv:
        corpus = json.loads((ROOT / "corpus" / "cases.json").read_text(encoding="utf-8"))
        ordered = {case["id"] for case in corpus["cases"] if case.get("ordered")}
        recorded = canonical(json.loads(OUTCOMES.read_text(encoding="utf-8")), ordered)
        outcomes = canonical(outcomes, ordered)
        if recorded != outcomes:
            for cid, entry in outcomes["cases"].items():
                if recorded["cases"].get(cid) != entry:
                    print(f"differs: {cid}", file=sys.stderr)
            if {k: v for k, v in recorded.items() if k != "cases"} != {k: v for k, v in outcomes.items() if k != "cases"}:
                print("differs: header", file=sys.stderr)
            return 1
        print(f"{len(outcomes['cases'])} cases match {OUTCOMES.name}", file=sys.stderr)
        return 0
    write(OUTCOMES, outcomes)
    write(RESULTS / "datafusion-timing.json", timing_record)
    if "--scale" in argv:
        write(RESULTS / "scale-datafusion.json", scale_run())
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
