"""Replay only the four pinned synthetic #206 benchmark records."""

import hashlib
import json
import re
import subprocess
import sys
from pathlib import Path


def digest(text):
    return hashlib.sha256(text.encode()).hexdigest()


def unique(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError("duplicate JSON field")
    return result


def decode(text):
    def reject_number(token):
        raise ValueError("expected unsigned integer")

    def natural(token):
        if token.startswith("-"):
            reject_number(token)
        return int(token)

    return json.loads(text, object_pairs_hook=unique, parse_int=natural,
                      parse_float=reject_number, parse_constant=reject_number)


def expected(smoke, mode):
    table = "orders" if smoke else "shop.orders"
    column = "customer_id"
    layout = [[column, "INT64"]]
    if smoke:
        layout = [["order_id", "INT64"], *layout, ["amount", "INT64"],
                  ["status", "STRING"], ["created", "DATE"]]
    schema = {table: layout}
    fingerprint = digest(json.dumps(schema, separators=(",", ":")))
    if mode == "project":
        for side in ("left", "right"):
            schema[f"four_mode_case_{side}"] = [[column, None]]
    group = f"SELECT {column} FROM {table} GROUP BY {column}"
    distinct = f"SELECT DISTINCT {column} FROM {table}"
    before, after = (group, distinct) if smoke else (distinct, group)
    index = layout.index([column, "INT64"])
    return {
        "origin": "smoke" if smoke else "corpus",
        "id": "smoke_group_by_equals_distinct" if smoke else "dedup-distinct-vs-group-by",
        "mode": mode, "status": "proven", "layout": schema, "before": before, "after": after,
        "certificate": {
            "format_version": 1, "binding_version": 1, "rule_version": 1,
            "compare_names": True, "ignore_row_order": True,
            "direction": "GroupByToDistinct" if smoke else "DistinctToGroupBy",
            "before_column": index, "after_column": index, "group_column": index,
            "before_name_sha256": digest(column), "after_name_sha256": digest(column),
            "before_sha256": digest(before), "after_sha256": digest(after),
            "schema_sha256": fingerprint, "source_sha256": digest(table),
        },
    }


def claim(cert):
    def fields(names):
        return json.dumps([cert[name] for name in names.split()])

    return "⟨" + ", ".join([
        fields("format_version binding_version rule_version"),
        fields("compare_names ignore_row_order"), json.dumps(cert["direction"]),
        fields("group_column before_column after_column"),
        fields("before_name_sha256 after_name_sha256"),
        fields("before_sha256 after_sha256 schema_sha256 source_sha256"),
    ]) + "⟩"


def run_identity(row):
    layout = digest(json.dumps(row["layout"], sort_keys=True, separators=(",", ":")))
    fields = [row[name] for name in ("origin", "id", "mode", "status")]
    return "⟨" + ", ".join(map(json.dumps, [*fields, layout])) + "⟩"


def inputs(row):
    tables = []
    for name, columns in sorted(row["layout"].items()):
        slots = []
        for column, kind in columns:
            dtype = "none" if kind is None else "some " + json.dumps(kind)
            slots.append(f"({json.dumps(column)}, {dtype})")
        tables.append(f"({json.dumps(name)}, [{', '.join(slots)}])")
    return f"⟨{json.dumps(row['before'])}, {json.dumps(row['after'])}, [{', '.join(tables)}]⟩"


def generate(report):
    if not isinstance(report, dict):
        raise ValueError("expected a benchmark report object")
    inventory = report.get("inventory")
    if not isinstance(inventory, list) or not all(
            isinstance(run, list) and len(run) == 4 and all(isinstance(item, str) for item in run)
            for run in inventory):
        raise ValueError("invalid run inventory")
    fingerprint = digest(json.dumps(sorted(inventory), separators=(",", ":")))
    if fingerprint != "8f72e8edab9a68f2bd438e8dcc56f10463a6a6ec61bcd748924e1617c5ecf989":
        raise ValueError("changed benchmark run identities or statuses")
    remaining = {json.dumps(expected(smoke, mode), sort_keys=True): (smoke, mode)
                 for smoke in (True, False) for mode in ("schema", "project")}
    lines = ["import GroupBinding", "open Prometheus.GroupRows"]
    records = []
    if type(report.get("recordings")) is not list:
        raise ValueError("missing recordings")
    for row in report["recordings"]:
        match = remaining.pop(json.dumps(row, sort_keys=True), None)
        if match is None:
            raise ValueError("unrecognized or repeated recording")
        smoke, mode = match
        name = ("smoke_" if smoke else "corpus_") + mode
        args = (f"{json.dumps(smoke)} {json.dumps(mode == 'project')} {inputs(row)} "
                f"{run_identity(row)} {claim(row['certificate'])}")
        records.append(f"Recording.mk {args}")
        lines.extend([f"theorem {name} : InputVerified {args} := (input_iff ..).mpr (by decide)",
                      f"#print axioms {name}"])
    if remaining or json.dumps(report, sort_keys=True) != json.dumps(
            dict(runs=476, proven=57, recordings=report["recordings"], inventory=inventory), sort_keys=True):
        raise ValueError("incomplete or changed benchmark")
    lines.extend([f"theorem complete_batch : BatchVerified [{', '.join(records)}] := "
                  "(batch_iff _).mpr (by decide)", "#print axioms complete_batch"])
    return "\n".join(lines) + "\n"


def audit(output):
    audit_names(output, {"smoke_schema", "smoke_project", "corpus_schema", "corpus_project", "complete_batch"})


def audit_names(output, expected):
    remaining = set(expected)
    allowed = {"propext", "Classical.choice", "Quot.sound"}
    for line in re.sub(r",\r?\n +", ", ", output).splitlines():
        match = re.fullmatch(
            r"'([\w.]+)' (?:depends on axioms: \[(.+)\]|does not depend on any axioms)", line)
        if not match or match[1] not in remaining:
            raise ValueError("unexpected or duplicate Lean audit")
        remaining.remove(match[1])
        dependencies = match[2].split(", ") if match[2] else []
        if len(set(dependencies)) != len(dependencies) or not set(dependencies) <= allowed:
            raise ValueError("unexpected axiom dependency")
    if remaining:
        raise ValueError("incomplete Lean audit")


if __name__ == "__main__":
    data = decode(Path(sys.argv[1]).read_text(encoding="utf8"))
    result = subprocess.run(["lean", "-j1", "-DwarningAsError=true", "--stdin"],
                            input=generate(data), encoding="utf8", stdout=subprocess.PIPE,
                            check=True, timeout=90)
    audit(result.stdout)
    print(result.stdout, end="")
