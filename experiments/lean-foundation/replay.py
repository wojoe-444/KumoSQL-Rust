"""Offline Lean 4.24.0 replay; invoke with python -ISB replay.py --lean PATH."""

import argparse
import hashlib
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory


HERE = Path(__file__).resolve().parent
DARWIN = HERE.parent / "conditional" / "darwin"
EXPECTED = "ac1ac29787c157a0a375f941866999438a0149ca8666612bfeba5ddae92a4ccc"
MODULES = {
    "Join": "JoinTrial.",
    "NullTruth": "JoinTrial.NullTruth.",
    "Darwin": "",
    "Rows": "Foundation.",
    "TrialBridge": "Foundation.",
    "DarwinBridge": "Foundation.",
    "Controls": "Foundation.Controls.",
}
REQUIRED = {"seedBag", "childBag", "Foundation.trial_inner", "Foundation.trial_left",
            "Foundation.seed_rows", "Foundation.child_rows", "Foundation.child_support"}


def regenerate(lean, scratch):
    generator = scratch / "generator"
    generator.mkdir()
    for filename in ("search.py", "proof.py", "run.py", "Model.lean"):
        shutil.copyfile(DARWIN / filename, generator / filename)
    sys.path.insert(0, str(generator))
    import proof
    invoke = proof.invoke
    proof.invoke = lambda executable, *args, **kwargs: invoke(executable, "-j1", *args, **kwargs)
    import run

    source, report = run.discover(lean)
    encoded = source.encode("utf-8")
    if hashlib.sha256(encoded).hexdigest() != EXPECTED:
        raise RuntimeError("Darwin emission changed; review the generated statements and proofs")
    (scratch / "Darwin.lean").write_bytes(encoded)
    print(report["lean"], "Darwin:", EXPECTED)


def audit(output, expected):
    seen = set()
    for line in output.splitlines():
        match = re.fullmatch(
            r"'([\w.]+)' (?:depends on axioms: \[(.*)\]|does not depend on any axioms)", line)
        if not match:
            raise RuntimeError(f"unexpected Lean output: {line}")
        name, raw = match.groups()
        used = set(raw.split(", ")) if raw else set()
        if name in seen or not used <= {"propext", "Classical.choice", "Quot.sound"}:
            raise RuntimeError(f"invalid dependency report: {line}")
        seen.add(name)
    if seen != set(expected):
        raise RuntimeError(f"axiom report mismatch: {seen ^ set(expected)}")


def mutations(check, controls):
    changes = [
        ("innerJoin Prod.fst Prod.fst", "innerJoin (fun r => some r.1) (fun r => some r.1)", 1),
        ("leftJoin Prod.fst Prod.fst", "innerJoin Prod.fst Prod.fst", 1),
        ("productRows (row ++ row)", "productRows ((row ++ row).take 1)", 1),
        ("∧ ¬ (branches", "∧ (branches", 4),
    ]
    for before, after, count in changes:
        if controls.count(before) != count:
            raise RuntimeError(f"stale mutation: {before}")
        controls = controls.replace(before, after)
    targets = {}
    for number, line in enumerate(controls.splitlines(), 1):
        if line.startswith("theorem "):
            name = line.split()[1]
        if "decide" in line and name != "order_matters":
            targets[number] = name
    output = check("--stdin", source=controls, status=1)
    errors = re.findall(r"^<stdin>:(\d+):\d+: error: Tactic `decide` proved that the proposition$",
                        output, re.M)
    if (len(targets) != 7 or sorted(map(int, errors)) != sorted(targets)
            or output.count("error") != 7 or output.count("is false") != 7):
        raise RuntimeError(f"unexpected negative results for {targets}\n{output}")
    print("Rejected:", ", ".join(targets.values()))


def replay(lean, scratch):
    env = {**os.environ, "LEAN_PATH": str(scratch)}
    env.pop("LEAN_SRC_PATH", None)

    def check(*args, source="", status=0):
        result = subprocess.run([lean, "-j1", "-DwarningAsError=true", *args], cwd=scratch,
                                env=env, input=source, encoding="utf-8", capture_output=True,
                                timeout=90, check=False)
        if result.returncode != status or result.stderr:
            raise RuntimeError(result.stdout + result.stderr)
        return result.stdout

    regenerate(lean, scratch)
    names = []
    for module, prefix in MODULES.items():
        path = scratch / f"{module}.lean"
        if module != "Darwin":
            root = HERE.parent / "lean-joins" if module in ("Join", "NullTruth") else HERE
            shutil.copyfile(root / path.name, path)
        source = path.read_text(encoding="utf-8")
        if re.search(r"\b(sorry|admit|axiom|native_decide|unsafe|set_option)\b", source):
            raise RuntimeError(f"unsupported declaration or tactic in {module}")
        names.extend(prefix + name for name in re.findall(r"^theorem (\w+)", source, re.M))
        printed = re.findall(r"^#print axioms (\w+)", source, re.M)
        audit(check("-o", f"{module}.olean", path.name), [prefix + name for name in printed])
    if not REQUIRED.issubset(names):
        raise RuntimeError(f"missing bridge or source result: {REQUIRED.difference(names)}")
    commands = "import Controls\n" + "".join(f"#print axioms {name}\n" for name in names)
    output = check("--stdin", source=commands)
    audit(output, names)
    print(output, end="")
    print(f"Audited {len(names)} theorems")
    mutations(check, (scratch / "Controls.lean").read_text(encoding="utf-8"))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--lean", type=Path, required=True)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="lean-foundation-") as private:
        replay(args.lean.resolve(strict=True), Path(private).resolve())
