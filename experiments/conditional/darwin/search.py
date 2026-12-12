"""Finite discovery only. The Lean driver decides which rules can be reused."""

from collections import Counter
from dataclasses import dataclass
from itertools import combinations, combinations_with_replacement, permutations, product


@dataclass(frozen=True, order=True)
class Relation:
    name: str
    op: str = ""
    other: str = ""

    def __str__(self):
        return self.name + self.op + self.other

    def rows(self, tables):
        lhs = tables[self.name]
        if not self.op:
            return lhs
        rhs = tables[self.other]
        if self.op == "+":
            return lhs + rhs
        if self.op == "*":
            return [key for key in lhs for match in rhs if key is not None and key == match]
        raise ValueError(self.op)


@dataclass(frozen=True, order=True)
class Branch:
    mode: str
    relation: Relation

    def __str__(self):
        return f"{self.mode}({self.relation})"

    def execute(self, probe, tables):
        rows = self.relation.rows(tables)
        output = Counter()
        for key, payload in probe:
            matches = [payload for row in rows if key is not None and row == key]
            output.update({
                "inner": matches, "outer": matches or [payload],
                "semi": matches[:1], "anti": [] if matches else [payload],
            }[self.mode])
        return output


@dataclass(frozen=True, order=True)
class Fact:
    child: str
    parent: str = ""

    def __str__(self):
        return f"{self.child} <= {self.parent}" if self.parent else f"unique({self.child})"

    def holds(self, tables):
        keys = [key for key in tables[self.child] if key is not None]
        if self.parent:
            return set(keys).issubset(tables[self.parent])
        return len(keys) == len(set(keys))


@dataclass(frozen=True)
class Law:
    lhs: tuple[Branch, ...]
    rhs: tuple[Branch, ...]
    facts: tuple[Fact, ...] = ()

    def __str__(self):
        plans = [" + ".join(map(str, side)) for side in (self.lhs, self.rhs)]
        return f"{', '.join(map(str, self.facts)) or 'true'} : {' = '.join(plans)}"

    def substitute(self, mapping):
        def plan(side):
            return tuple(Branch(term.mode, mapping[term.relation.name]) for term in side)
        return Law(plan(self.lhs), plan(self.rhs))

    def compare(self, probe, tables):
        return [sum((term.execute(probe, tables) for term in side), Counter())
                for side in (self.lhs, self.rhs)]


def grammar():
    atoms = [Branch(mode, Relation(name))
             for mode in ("inner", "outer", "semi", "anti") for name in "ab"]
    plans = [(atom,) for atom in atoms] + list(combinations_with_replacement(atoms, 2))
    yield from (Law(lhs, rhs) for lhs, rhs in combinations(plans, 2)
                if not set(lhs).intersection(rhs))


def expand(learned):
    composites = [Relation(lhs, op, rhs) for lhs, rhs in combinations("abc", 2)
                  for op in ("+", "*")]
    for source in learned:
        for first, second in permutations(composites, 2):
            mapping = {"a": first, "b": second}
            yield source.substitute(mapping), mapping


def examples(names, holdout=False):
    if holdout:
        probe = [(None, 0), (-7, 0), (-7, 0), (83, 0), (83, 5), (999, None)]
        for counts in product((0, 1, 3, 5), repeat=len(names)):
            for extra in product((0, 2), repeat=len(names)):
                yield probe, {name: [None, None] + [-7] * count + [83] * more
                              for name, count, more in zip(names, counts, extra)}
    else:
        for counts in product(range(3), repeat=len(names)):
            yield [(None, 1), (0, 2), (0, 2)], {
                name: [None] + [0] * count for name, count in zip(names, counts)}


def mine(names, candidates):
    """Hit all observed failures with at most two base facts; retain minimal covers."""
    worlds = list(examples(names))
    facts = [Fact(name) for name in names] + [Fact(*pair) for pair in permutations(names, 2)]
    excluded = {fact: {idx for idx, (_, tables) in enumerate(worlds) if not fact.holds(tables)}
                for fact in facts}
    stats = Counter()
    survivors = []
    for candidate, mapping in candidates:
        stats["generated"] += 1
        results = [candidate.compare(*world) for world in worlds]
        failures = {idx for idx, (lhs, rhs) in enumerate(results) if lhs != rhs}
        if not failures:
            stats["unfalsified_skipped"] += 1
            continue
        stats["falsified"] += 1
        minimal = []
        for size in (1, 2):
            for guard in combinations(facts, size):
                if any(set(smaller).issubset(guard) for smaller in minimal):
                    continue
                blocked = set.union(*(excluded[fact] for fact in guard))
                if not failures <= blocked:
                    continue
                minimal.append(guard)
                admitted = sorted(set(range(len(worlds))) - blocked)
                law = Law(candidate.lhs, candidate.rhs, guard)
                terms = set(law.lhs + law.rhs)
                variation = [len({tuple(sorted(term.execute(*worlds[idx]).items()))
                                  for idx in admitted}) for term in terms]
                if min(variation) < 2:
                    continue
                stats["rescued_contracts"] += 1
                score = (len(terms), len({term.relation.op for term in terms}),
                         sum(variation), len(admitted), -len(guard))
                survivors.append((score, law, mapping))
        if not minimal:
            stats["no_cover"] += 1
    survivors.sort(key=lambda result: result[0], reverse=True)
    return stats, survivors
