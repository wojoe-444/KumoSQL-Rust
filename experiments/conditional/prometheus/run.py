"""Offline fixture drift check, kernel replay and stdin certificate checker."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile


HERE = Path(__file__).resolve().parent
FIXTURES = HERE.parents[2] / "crates/kumosql/tests/fixtures"
PINS = {
    "smoke_count_column_vs_count_star": "77a3ce7cfdc5a4cb3eaffaf102728ed05a79dda22227846f6328ea3a0149e6a7",
    "smoke_not_null_filter_is_redundant": "ed2266cb51c1c5579a06de344cd30758e5fb50c7dc31394119b1adca739d0462",
    "smoke_distinct_on_unique_key": "193f4567aa4c1d48254c87e89d21c4cd913660043f67bb776002c4d29977ce59",
    "smoke_group_by_equals_distinct": "d01d3c56b897ababd3086eba729e6de5ec3df529763347b097503fc403af7039",
}


def verify_fixtures():
    floor = json.loads((FIXTURES / "four_mode_floor.json").read_text(encoding="utf8"))
    for name, pin in PINS.items():
        text = (FIXTURES / "four_mode_smoke" / f"{name}.json").read_text(encoding="utf8")
        if hashlib.sha256(text.encode()).hexdigest() != pin:
            raise SystemExit(f"unknown: fixture drift for {name}")
        case = json.loads(text)
        if floor.get(name, {}).get(case["weakest_mode"]) != "proved":
            raise SystemExit(f"unknown: raw floor drift for {name}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--lean", default="lean", help="Lean 4.24.0 executable")
    parser.add_argument("--case", choices=[*PINS, "shared_join"], help="read certificate from stdin instead of testing")
    args = parser.parse_args()
    verify_fixtures()
    with tempfile.TemporaryDirectory(prefix="prometheus-") as build:
        opts = dict(cwd=HERE, env={**os.environ, "LEAN_PATH": build})
        version = subprocess.check_output([args.lean, "--version"], **opts)
        if not version.startswith(b"Lean (version 4.24.0,"):
            raise SystemExit("expected Lean 4.24.0")
        lean = [args.lean, "-DwarningAsError=true"]
        subprocess.run([*lean, "-o", str(Path(build) / "Replay.olean"), "Replay.lean"], check=True, **opts)
        cmd = [*lean, "--run", "Main.lean"]
        if args.case:
            cmd.append(args.case)
        return subprocess.run(cmd, **opts).returncode


if __name__ == "__main__":
    raise SystemExit(main())
