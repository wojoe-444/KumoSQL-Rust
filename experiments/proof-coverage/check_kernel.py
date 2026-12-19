"""Regenerate the --kernel Lean modules and challenge their theorems with source mutants.

`python check_kernel.py` checks that every registered module equals the Lean that
`--kernel` generates from the current Rust, byte for byte. `--regenerate`
rewrites them. `--challenge` also compiles the prelude, the specification the
theorems refer to (`spec`, independent of the modules), the modules, the files
written against them (`support`) and the theorems, then runs every negative
control in kernel_mutations.json. check_lean.py runs both checks.
"""
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory
import threading

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
REGISTRY = HERE / "kernel_mutations.json"
HEADER = "/- Generated with --kernel "
_TRANSLATOR_LOCK = threading.Lock()
_TRANSLATOR = None


def registry():
    return json.loads(REGISTRY.read_text(encoding="utf-8"))


def build_translator():
    """Build sql-proof-inventory once and return its executable path."""
    global _TRANSLATOR
    with _TRANSLATOR_LOCK:
        if _TRANSLATOR is not None:
            return _TRANSLATOR
        result = subprocess.run(
            ["cargo", "build", "--locked", "--quiet", "--manifest-path", str(HERE / "Cargo.toml"),
             "--message-format=json"],
            cwd=ROOT, capture_output=True, encoding="utf-8", check=True, timeout=600,
        )
        exe = None
        for line in result.stdout.splitlines():
            try:
                msg = json.loads(line)
            except json.JSONDecodeError:
                continue
            if msg.get("reason") == "compiler-artifact" and msg.get("executable"):
                exe = msg["executable"]
        if not exe:
            raise RuntimeError("cargo build produced no executable for sql-proof-inventory")
        _TRANSLATOR = exe
        return _TRANSLATOR


def translate(root, source, binary=None):
    exe = binary or build_translator()
    return subprocess.run(
        [exe, "--kernel", source],
        cwd=root, capture_output=True, encoding="utf-8", timeout=240,
    )


def generated(root, source, binary=None):
    result = translate(root, source, binary=binary)
    if result.returncode:
        raise ValueError(result.stderr)
    return result.stdout


def verify():
    reg = registry()
    exe = build_translator()
    outputs = {ROOT / m["output"] for m in reg["modules"]}
    for module in reg["modules"]:
        if generated(ROOT, module["source"], binary=exe) != (ROOT / module["output"]).read_text(encoding="utf-8"):
            raise ValueError(f"stale {module['output']}, review the Rust change and regenerate "
                             "with check_kernel.py --regenerate")
    # A generated module outside the registry would escape the drift check.
    for path in (ROOT / "experiments").rglob("*.lean"):
        if path.read_text(encoding="utf-8").startswith(HEADER) and path not in outputs:
            raise ValueError(f"{path} is generated with --kernel but not registered")


def regenerate():
    exe = build_translator()
    for module in registry()["modules"]:
        (ROOT / module["output"]).write_bytes(generated(ROOT, module["source"], binary=exe).encode())


def mutate(source, old, new):
    if source.count(old) != 1:
        raise ValueError(f"expected one mutation site for {old!r}")
    return source.replace(old, new)


def lean_env(*paths):
    env = dict(os.environ, LEAN_PATH=os.pathsep.join(map(str, paths)))
    env.pop("LEAN_SRC_PATH", None)
    return env


def mutated_tree(reg, tmp, change):
    """Copy every Rust file the translator reads into tmp, with one change applied."""
    for name in [m["source"] for m in reg["modules"]] + reg["reads"]:
        text = (ROOT / name).read_text(encoding="utf-8")
        if name == change["source"]:
            text = mutate(text, change["old"], change["new"])
        dest = tmp / name
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_bytes(text.encode())


def compile_into(lean, path, out, env):
    """Compile one Lean file in place, writing its .olean into out."""
    return subprocess.run(
        [lean, "-j1", "-DwarningAsError=true", "-o", str(out / (path.stem + ".olean")), path.name],
        env=env, cwd=path.parent, capture_output=True, encoding="utf-8", timeout=240)


def theorems(path):
    return set(re.findall(r"^theorem (\w+)", path.read_text(encoding="utf-8"), re.M))


def proof_of(reg, theorem):
    """The registered theorem file that declares `theorem`."""
    found = [ROOT / name for name in reg["proofs"] if theorem in theorems(ROOT / name)]
    if len(found) != 1:
        raise ValueError(f"mutation names unknown theorem {theorem}")
    return found[0]


def reject(lean, compiled, reg, change):
    """Regenerate with one mutation; the modules must elaborate and the theorem must fail."""
    proof_path = proof_of(reg, change["theorem"])
    proof = proof_path.read_text(encoding="utf-8")
    with TemporaryDirectory(prefix="kumosql-kernel-") as directory:
        tmp = Path(directory)
        mutated_tree(reg, tmp, change)
        env = lean_env(tmp, compiled)
        changed = False
        for module in reg["modules"]:
            result = translate(tmp, module["source"])
            if result.returncode:
                raise ValueError(f"mutation not translated for {change['old']!r}: {result.stderr}")
            output = Path(module["output"]).name
            changed |= result.stdout != (ROOT / module["output"]).read_text(encoding="utf-8")
            (tmp / output).write_bytes(result.stdout.encode())
            built = subprocess.run(
                [lean, "-j1", "-DwarningAsError=true", "-o", Path(output).stem + ".olean", output],
                env=env, cwd=tmp, capture_output=True, encoding="utf-8", timeout=240)
            if built.returncode:
                raise ValueError(f"mutant of {output} does not elaborate for {change['old']!r}: "
                                 f"{(built.stdout + built.stderr)[:800]}")
        if not changed:
            raise ValueError(f"mutation did not change the generated Lean: {change['old']!r}")
        # Files written against the modules (a denotation of their types) see the mutant.
        for name in reg.get("support", []):
            built = compile_into(lean, ROOT / name, tmp, env)
            if built.returncode:
                raise ValueError(f"{name} does not elaborate against the mutant for "
                                 f"{change['old']!r}: {(built.stdout + built.stderr)[:800]}")
        (tmp / proof_path.name).write_bytes(proof.encode())
        rejected = subprocess.run([lean, "-j1", proof_path.name], env=env, cwd=tmp,
                                  capture_output=True, encoding="utf-8", timeout=240)
    report = rejected.stdout + rejected.stderr
    # Lean reports every failing declaration; attribute each error to the
    # theorem declared above its line.
    failing = set()
    for line in re.findall(re.escape(proof_path.name) + r":(\d+):\d+: error", report):
        failing.update(re.findall(r"^theorem (\w+)",
                                  "\n".join(proof.splitlines()[:int(line)]), re.M)[-1:])
    if rejected.returncode == 0 or change["theorem"] not in failing:
        raise ValueError(f"expected {change['theorem']} to reject {change['old']!r}: {report[:800]}")


def refuse(reg, change):
    """Apply an out-of-subset change; the translator must stop with the expected error."""
    with TemporaryDirectory(prefix="kumosql-kernel-") as directory:
        tmp = Path(directory)
        mutated_tree(reg, tmp, change)
        result = translate(tmp, change["source"])
    if (not result.returncode or "unsupported Rust in kernel" not in result.stderr
            or change["expect"] not in result.stderr):
        raise ValueError(f"translator did not refuse {change['new']!r}: {result.stderr}")


def challenge(lean, compiled):
    """Run every negative control. `compiled` holds KernelPrelude.olean and the
    specifications; each mutant's modules are compiled into a fresh directory
    searched first."""
    reg = registry()
    for change in reg["mutations"]:
        proof_of(reg, change["theorem"])
    # Build the translator once so the parallel runs invoke the binary directly.
    build_translator()
    jobs = [lambda c=c: reject(lean, compiled, reg, c) for c in reg["mutations"]]
    jobs += [lambda c=c: refuse(reg, c) for c in reg["refusals"]]
    with ThreadPoolExecutor(max_workers=max(1, min(8, os.cpu_count() or 2))) as pool:
        for future in [pool.submit(job) for job in jobs]:
            future.result()
    print(f"Kernel controls: {len(reg['mutations'])} mutations rejected by their theorems, "
          f"{len(reg['refusals'])} refused by the translator")


def build_all(lean, out):
    """Compile the prelude, the specification, the registered modules, the support files and
    the theorem files into out, in that order."""
    reg = registry()
    env = lean_env(out)
    names = [reg["prelude"]] + reg.get("spec", []) + [m["output"] for m in reg["modules"]] \
        + reg.get("support", []) + reg["proofs"]
    for name in names:
        result = compile_into(lean, ROOT / name, out, env)
        if result.returncode:
            raise ValueError(result.stdout + result.stderr)


if __name__ == "__main__":
    if sys.argv[1:] == ["--regenerate"]:
        regenerate()
    elif not sys.argv[1:]:
        verify()
    elif sys.argv[1:] == ["--challenge"]:
        verify()
        lean = shutil.which("lean")
        if lean is None:
            sys.exit("lean is not on PATH")
        with TemporaryDirectory(prefix="kumosql-kernel-") as directory:
            build_all(lean, Path(directory))
            challenge(lean, Path(directory))
    else:
        sys.exit("use no argument to check drift, --regenerate to update, --challenge for controls")
