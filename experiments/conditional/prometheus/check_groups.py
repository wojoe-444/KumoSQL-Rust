"""Run the offline grouping trial without reusing a report or Lean modules."""

import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory

from replay_groups import audit_names

HERE = Path(__file__).resolve().parent
MODULES = {
    "Replay": ("Prometheus", "decreases localSound checkSound"),
    "GroupRows": ("Prometheus.GroupRows", "aligned columns_iff group_count distinct_count unique_bag"),
    "GroupBinding": ("Prometheus.GroupRows", "batch_iff input_iff unique_request run_iff verified_iff replay"),
}


def check():
    with TemporaryDirectory() as directory:
        work = Path(directory).resolve()
        report = work / "report.json"
        env = dict(os.environ, KUMOSQL_GROUP_DISTINCT_REPORT=str(report), LEAN_PATH=str(work))
        subprocess.run(["cargo", "test", "--locked", "--offline", "-j1", "-p", "kumosql",
                        "--test", "integration", "four_mode_harness::independent_proof_path_coverage_of_proven_verdicts",
                        "--", "--exact"], cwd=HERE.parents[2], env=env, check=True)
        if not report.is_file() or not report.stat().st_size:
            raise RuntimeError("Harness did not emit a fresh grouping report")
        for module, (namespace, names) in MODULES.items():
            result = subprocess.run(["lean", "-j1", "-DwarningAsError=true", "-o", work / f"{module}.olean",
                                     f"{module}.lean"], cwd=HERE, env=env, check=True,
                                    stdout=subprocess.PIPE, encoding="utf8")
            audit_names(result.stdout, {f"{namespace}.{name}" for name in names.split()})
            print(result.stdout, end="", flush=True)
        subprocess.run([sys.executable, "-B", "replay_groups.py", report], cwd=HERE, env=env, check=True)
        subprocess.run([sys.executable, "-B", "-m", "unittest", "test_replay_groups"],
                       cwd=HERE, env=env, check=True)


if __name__ == "__main__":
    check()
