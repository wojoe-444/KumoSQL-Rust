"""Infer restriction laws from finite examples and emit Lean obligations."""

import sys
from collections import Counter
from itertools import combinations, combinations_with_replacement, product


ATOMS = {
    'defined': 'body row ≠ none',
    'rejected': 'keeps (body row) ≠ true',
    'covered': '(keeps (body row) = true → ∃ other ∈ rows, gate other = true ∧ '
               'keeps (body other) = true ∧ observe other = observe row)',
    'false': 'body row = some .isFalse',
    'unknown': 'body row = some .unknown',
}


def evaluate(rows):
    if any(outcome == 'E' for _, outcome, _ in rows):
        return None
    return Counter(value for _, outcome, value in rows if outcome == 'T')


def examples(limit):
    domain = list(product([False, True], 'TFUE', [0, 1]))
    for size in range(limit + 1):
        for rows in combinations_with_replacement(domain, size):
            retained = [row for row in rows if row[0]]
            before, after = evaluate(retained), evaluate(rows)
            support = {value for _, outcome, value in retained if outcome == 'T'}
            facts = set(ATOMS)
            for kept, outcome, value in rows:
                if not kept:
                    if outcome == 'E':
                        facts.discard('defined')
                    if outcome == 'T':
                        facts.discard('rejected')
                        if value not in support:
                            facts.discard('covered')
                    if outcome != 'F':
                        facts.discard('false')
                    if outcome != 'U':
                        facts.discard('unknown')
            labels = {'bag': before == after,
                      'support': before == after if None in (before, after)
                      else set(before) == set(after)}
            yield rows, before is None, facts, labels


def infer(mode, corpus):
    candidates = [(mask, atoms) for mask in (False, True) for size in range(len(ATOMS) + 1)
                  for atoms in combinations(ATOMS, size)]
    rejected = {}
    for rows, failed, facts, labels in corpus:
        for mask, atoms in candidates:
            if (mask, atoms) not in rejected and (
                    (mask and failed) or facts.issuperset(atoms)) != labels[mode]:
                rejected[mask, atoms] = rows
    survivors = set(candidates) - rejected.keys()
    cost = min(int(mask) + len(atoms) for mask, atoms in survivors)
    winner, = [rule for rule in survivors if int(rule[0]) + len(rule[1]) == cost]
    mask, atoms = winner
    print(mode, winner)
    if mask:
        print('  without masking:', rejected[False, atoms])
    for atom in atoms:
        print('  without', atom, rejected[mask, tuple(item for item in atoms if item != atom)])
    return winner


def obligation(mode, rule):
    mask, atoms = rule
    result = ' ∧ '.join(ATOMS[atom] for atom in atoms) or 'True'
    if mode == 'bag':
        observation = '''SameBag ((whereBag body (rows.filter gate)).map (List.map observe))
        ((whereBag body rows).map (List.map observe))'''
        proof = 'exact restrict_iff rows gate body observe'
    else:
        observation = 'SameSupport observe (whereBag body (rows.filter gate)) (whereBag body rows)'
        proof = 'exact support_restrict_iff observe rows gate body'
    prefix = 'Fails body (rows.filter gate) ∨ ' if mask else ''
    bits = ', '.join(str(bit).lower() for bit in [mask, *(name in atoms for name in ATOMS)])
    distinct = str(mode == 'support').lower()
    return f'''example : ∀ rows, Search.agrees {distinct} rows ↔ Search.predicts ⟨{bits}⟩ rows :=
  (Search.attained {distinct}).2
theorem inferred_{mode} {{Row Output : Type}} (rows : List Row) (gate : Row → Bool)
    (body : Row → Eval) (observe : Row → Output) :
    {observation} ↔
      {prefix}∀ row ∈ rows, gate row = false → {result} := by
  {proof}
#print axioms inferred_{mode}
'''


def check_corpus(corpus):
    seen = set()
    for rows, *_ in corpus:
        if len(rows) > 3 or any(
                type(gate) is not bool or outcome not in ('T', 'F', 'U', 'E')
                or type(value) is not int or value not in (0, 1)
                for gate, outcome, value in rows):
            raise ValueError('unexpected restriction example')
        key = tuple(sorted(rows))
        if key in seen:
            raise ValueError('duplicate restriction multiset')
        seen.add(key)
    if len(seen) != 969:
        raise ValueError('incomplete restriction corpus')


def discover():
    corpus = list(examples(3))
    check_corpus(corpus)
    print(len(corpus), 'synthetic restriction examples')
    source = 'import MinimalObservation\nopen Foundation JoinTrial.GuardedErrors\n'
    for mode in ('bag', 'support'):
        source += obligation(mode, infer(mode, corpus))
    return source


if __name__ == '__main__':
    sys.stdout.reconfigure(encoding='utf-8')
    print(discover())
