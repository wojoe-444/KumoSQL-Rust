"""One deterministic two-generation run, including controls. No saved proof is trusted."""

import argparse
from dataclasses import replace
import hashlib
import json
from pathlib import Path
import sys

from proof import assemble, check, invoke, negative_checks, scalar, theorem
from search import examples, expand, grammar, mine


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def witness(probe, tables, lhs, rhs):
    def bag(counts):
        return list(counts.items())
    return dict(probe=probe, tables=tables, lhs=bag(lhs), rhs=bag(rhs))


def evaluate(law, variables):
    removals = {}
    counts = {"training": 0, "holdout": 0}
    nonvacuous = None
    for split in counts:
        for probe, tables in examples(variables, holdout=split == "holdout"):
            missing = [fact for fact in law.facts if not fact.holds(tables)]
            lhs, rhs = law.compare(probe, tables)
            if not missing:
                require(lhs == rhs, f"{split} disagreement: {law}")
                counts[split] += 1
                if (not nonvacuous and split == "holdout" and lhs.total() > len(probe)
                        and all(-7 in rows for rows in tables.values())
                        and len({rows.count(-7) for rows in tables.values()}) > 1):
                    nonvacuous = witness(probe, tables, lhs, rhs)
            elif len(missing) == 1 and lhs != rhs:
                removals.setdefault(str(missing[0]), witness(probe, tables, lhs, rhs))
    require(nonvacuous and counts["training"], "vacuity control failed")
    require(len(removals) == len(law.facts), "missing single-premise witness")
    return dict(law=str(law), admitted=counts, nonvacuous=nonvacuous, drop=removals)


def overfit(seed):
    """Cap the first branch per probe occurrence, not after payload aggregation."""
    for split in ("training", "holdout"):
        for probe, tables in examples("ab", holdout=split == "holdout"):
            if not all(fact.holds(tables) for fact in seed.facts):
                continue
            lhs, rhs = seed.compare(probe, tables)
            for row in probe:
                copies = seed.lhs[0].execute([row], tables).total()
                lhs[row[1]] -= max(0, copies - 2)
            if lhs != rhs:
                require(split == "holdout", "cap detected during training")
                return witness(probe, tables, lhs, rhs)
    raise RuntimeError("holdout missed cap mutation")


def discover(lean):
    version = invoke(lean, "--version")
    require(version.returncode == 0 and version.stdout.startswith("Lean (version 4.24.0,"),
            "expected Lean 4.24.0")
    first_stats, first = mine("ab", ((law, None) for law in grammar()))
    _, seed, _ = first[0]
    seed_proof = theorem("seed", "ab", seed)
    check(lean, assemble(seed_proof))
    library = [seed]
    second_stats, second = mine("abc", expand(library))
    _, child, mapping = second[0]
    source = assemble(seed_proof, theorem("child", "abc", child, mapping))
    audited = check(lean, source)

    ablation = scalar("withoutSeed", "abc", child)
    challenges = {"capped": scalar("capped", "ab", seed, cap=True)}
    for name, variables, law, substitution in [("seed", "ab", seed, None),
                                              ("child", "abc", child, mapping)]:
        for idx, fact in enumerate(law.facts):
            weakened = replace(law, facts=tuple(other for other in law.facts if other != fact))
            label = f"{name}Drop{idx}"
            challenges[label] = scalar(label, variables, weakened, substitution)
    rejected = negative_checks(lean, ablation, seed_proof, challenges)
    return source, {
        "lean": version.stdout.strip(), "axioms": audited,
        "source_sha256_utf8_lf": hashlib.sha256(source.encode()).hexdigest(),
        "seed": dict(search=first_stats, **evaluate(seed, "ab")),
        "child": dict(search=second_stats, **evaluate(child, "abc")),
        "expanded_without_library": len(list(expand([]))),
        "direct_child_without_reuse": "unknown",
        "failed_lean_attempts": rejected,
        "cap_survives_training_but_fails_holdout": overfit(seed),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--lean", type=Path, required=True)
    parser.add_argument("--emit", action="store_true", help="stdout: Lean source instead of JSON")
    args = parser.parse_args()
    source, report = discover(args.lean.resolve(strict=True))
    if args.emit:
        sys.stdout.buffer.write(source.encode())
    else:
        print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
