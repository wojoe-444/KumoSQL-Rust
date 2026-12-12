"""Fixed-profile guarded FD conflicts, with a direct finite oracle (#218)."""

from itertools import combinations, product


def close(width, left, right, visible, rules):
    """Return the least forced agreement mask, or None for an impossible pair."""
    equal = visible | (((1 << width) - 1) & ~(left | right))
    both = left & right
    rules = tuple(rules)
    while True:
        previous = equal
        for guard, determinant, consequence in rules:
            if not guard & ~both and not determinant & ~equal:
                equal |= consequence
        if equal & (left ^ right):
            return None
        if equal == previous:
            return equal


def realize(width, left, right, equal):
    first = tuple(0 if left & (1 << slot) else None for slot in range(width))
    second = tuple(None if not right & (1 << slot) else
                   int(first[slot] is not None and not equal & (1 << slot))
                   for slot in range(width))
    return first, second


def oracle(width, catalog):
    """Index actual ordered row pairs by profiles, agreement and violated rule IDs."""
    rows = list(product((None, 0, 1), repeat=width))
    slots = range(width)

    def profile(row):
        return sum(1 << slot for slot in slots if row[slot] is not None)

    pairs = {}
    for first, second in product(rows, repeat=2):
        def agrees(mask):
            return all(first[slot] == second[slot] for slot in slots if mask & (1 << slot))

        failures = 0
        for index, (guard, determinant, consequence) in enumerate(catalog):
            active = all(None not in (first[slot], second[slot])
                         for slot in slots if guard & (1 << slot))
            if active and agrees(determinant) and not agrees(consequence):
                failures |= 1 << index
        equal = sum(1 << slot for slot in slots if first[slot] == second[slot])
        pairs.setdefault((profile(first), profile(second)), {})[first, second] = equal, failures
    return pairs


def replay(width, limit):
    masks = range(1 << width)
    catalog = [(guard, determinant, 1 << slot) for guard, determinant in product(masks, repeat=2)
               for slot in range(width) if not determinant & (1 << slot)]
    pairs = oracle(width, catalog)
    checked = conflicts = impossible = 0
    for size in range(limit + 1):
        for indices in combinations(range(len(catalog)), size):
            rules = [catalog[index] for index in indices]
            selected = sum(1 << index for index in indices)
            for (left, right), actual in pairs.items():
                legal = {equal for equal, failures in actual.values() if not failures & selected}
                for visible in masks:
                    possible = {equal for equal in legal if not visible & ~equal}
                    forced = close(width, left, right, visible, rules)
                    if forced is None:
                        impossible += 1
                        if possible:
                            raise ValueError('missed feasible pair')
                    else:
                        witness = realize(width, left, right, forced)
                        agreement, failures = actual[witness]
                        if agreement != forced or failures & selected or visible & ~agreement:
                            raise ValueError('invalid witness')
                        if any(forced & ~equal for equal in possible):
                            raise ValueError('agreement is not least')
                        conflicts += len(masks) - (1 << forced.bit_count())
                    checked += 1
    return checked, impossible, conflicts


if __name__ == '__main__':
    if close(3, 7, 7, 1, iter([(0, 2, 4), (0, 1, 2)])) != 7:
        raise ValueError('one-shot rule chain did not saturate')
    for width, limit in [(2, 16), (3, 2)]:
        print(width, replay(width, limit), flush=True)
