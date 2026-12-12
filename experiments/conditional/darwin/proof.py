"""Compile a candidate to Lean, not a certificate of its finite test results."""

import os
from pathlib import Path
import re
import subprocess
from tempfile import TemporaryDirectory


MODEL = Path(__file__).with_name("Model.lean").read_text(encoding="utf-8")
ALLOWED = {"propext", "Classical.choice", "Quot.sound"}


def argument(relation, bags):
    lhs, rhs = relation.name, relation.other
    if not relation.op:
        value = lhs
    elif bags:
        value = f"({lhs} ++ {rhs})" if relation.op == "+" else f"(pairs {lhs} {rhs})"
    else:
        value = f"({lhs} {relation.op} {rhs})"
    return f"(hits key {value})" if bags else value


def expression(side, bags):
    return " + ".join(f"{term.mode} {argument(term.relation, bags)}" for term in side)


def premise(fact, bags):
    if bags:
        return f"Included {fact.child} {fact.parent}" if fact.parent else f"Unique {fact.child}"
    return f"{fact.child} > 0 → {fact.parent} > 0" if fact.parent else f"{fact.child} ≤ 1"


def scalar(name, variables, law, mapping=None, cap=False):
    guards = "".join(f"\n    (h{idx} : {premise(fact, False)})"
                     for idx, fact in enumerate(law.facts))
    lhs, rhs = (expression(side, False) for side in (law.lhs, law.rhs))
    if cap:
        branch = expression(law.lhs[:1], False)
        lhs = lhs.replace(branch, f"min 2 ({branch})", 1)
    if mapping:
        args = " ".join(argument(mapping[var], False) for var in "ab")
        script = f"  apply seed {args} <;> simp only [positive_product] <;> omega"
    else:
        modes = sorted({term.mode for term in law.lhs + law.rhs})
        script = f"  simp only [{', '.join(modes)}]\n  omega"
    return f"""theorem {name} ({' '.join(variables)} : Nat){guards} :
    {lhs} = {rhs} := by
{script}
"""


def theorem(name, variables, law, mapping=None):
    guards = "".join(f"\n    (h{idx} : {premise(fact, True)})"
                     for idx, fact in enumerate(law.facts))
    lhs, rhs = (expression(side, True) for side in (law.lhs, law.rhs))
    args = " ".join([f"(hits key {var})" for var in variables]
                    + [f"(h{idx} key)" for idx in range(len(law.facts))])
    ops = {term.relation.op for term in law.lhs + law.rhs}
    rules = [rule for op, rule in [("+", "hits_append"), ("*", "hits_pairs")] if op in ops]
    reduce = f"  simp only [{', '.join(rules)}]\n" if rules else ""
    return scalar(name, variables, law, mapping) + f"""
theorem {name}Bag {{Payload : Type}} (probe : List (Key × Payload))
    ({' '.join(variables)} : RightBag){guards} :
    project probe (fun key => {lhs}) =
    project probe (fun key => {rhs}) := by
  apply liftCopies
  intro key
{reduce}  exact {name} {args}
"""


def assemble(*parts):
    source = "\n".join((MODEL, *parts))
    names = re.findall(r"^theorem (\w+)", source, re.M)
    return source + "\n" + "".join(f"#print axioms {name}\n" for name in names)


def invoke(lean, *options, source=""):
    with TemporaryDirectory(prefix="darwin-") as private:
        env = {**os.environ, "LEAN_PATH": private}
        env.pop("LEAN_SRC_PATH", None)
        return subprocess.run([lean, "-DwarningAsError=true", *options], cwd=private,
                              env=env, input=source, encoding="utf-8", capture_output=True,
                              timeout=90, check=False)


def audit(output, names):
    dependencies = {}
    for line in output.splitlines():
        match = re.fullmatch(r"'(\w+)' (?:depends on axioms: \[(.*)\]|does not depend on any axioms)", line)
        if not match:
            raise RuntimeError(f"unexpected Lean output: {line}")
        name, raw = match.groups()
        used = set(raw.split(", ")) if raw else set()
        if name in dependencies or not used <= ALLOWED:
            raise RuntimeError(f"bad axiom report: {line}")
        dependencies[name] = sorted(used)
    if set(dependencies) != set(names):
        raise RuntimeError("incomplete axiom report")
    return dependencies


def check(lean, source):
    names = re.findall(r"^theorem (\w+)", source, re.M)
    if re.search(r"\b(sorry|admit|axiom|native_decide|unsafe|set_option|import)\b", source):
        raise RuntimeError("unsupported declaration or tactic")
    result = invoke(lean, "--stdin", source=source)
    if result.returncode or result.stderr:
        raise RuntimeError(result.stdout + result.stderr)
    return audit(result.stdout, names)


def negative_checks(lean, ablation, seed_proof, challenges):
    """Require exactly the intended arithmetic failures, not just a nonzero exit."""
    source = MODEL + "\n" + ablation
    expected = {len(source.splitlines()): "withoutSeed"}
    source += "\n" + seed_proof
    for label, challenge in challenges.items():
        source += "\n" + challenge
        expected[len(source.splitlines())] = label
    result = invoke(lean, "--stdin", source=source)
    failures = re.findall(r"^<stdin>:(\d+):\d+: error: omega could not prove the goal:",
                          result.stdout, re.M)
    if (result.returncode != 1 or result.stderr or result.stdout.count("error") != len(expected)
            or sorted(map(int, failures)) != sorted(expected)):
        raise RuntimeError(f"unexpected negative-control result: {expected}\n"
                           + result.stdout + result.stderr)
    return list(expected.values())
