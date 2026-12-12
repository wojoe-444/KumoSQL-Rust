"""Audit the grouping stack and compare closure with graph and row decisions."""

from itertools import combinations, product

from replay_dependencies import AUDITS, audit
from replay_maximal import MODULES
from replay_policies import COMMON, decode_record, enumerate_safe, profile, run, witness_table


PREFIX = 'Dependency.Guarded.Profiles.Closure.'
EXTRA = {
    'DependencyRepairs': AUDITS['DependencyRepairs'],
    **MODULES,
    'ProfileClosure': (PREFIX, 'closed realizes conflict_iff'),
    'ProfileDecision': (PREFIX, 'free_iff decision_iff build_eq direct'),
    'ClosurePolicy': (PREFIX, 'accepts_iff agrees_search firstConflict_eq absent explains'),
}
DRIVER = 'import ClosurePolicy' + COMMON + '''        let answers := (List.range 16).map fun bits =>
          let policy := fun flags => bits.testBit (indexOfMask flags)
          let original := (graph.find? (Graph.allowed policy)).isNone
          let revised := Closure.accepts rules (slots visible) (slots hidden) policy
          original.toNat + 2 * revised.toNat
        let masks := Graph.masks 2
        let witnesses := masks.flatMap fun left => masks.filterMap fun right => do
          if !Closure.conflict left right rules (slots visible) (slots hidden) then none else
            let second := Closure.buildSecond left right rules (slots visible)
            return [Int.ofNat (indexOfMask left), Int.ofNat (indexOfMask right)] ++
              cells (Closure.first left) ++ cells second
        IO.println s!"[{system},{visible},{hidden},{answers},{witnesses}]"
'''


def challenge(module, reports):
    lines = reports.splitlines()
    for index, line in enumerate(lines):
        name = line.split("'")[1]
        for replacement in ([], [line, line], [f"'{name}' depends on axioms: [sorryAx]"],
                            [f"'{name}' depends on axioms: [propext, propext]"]):
            altered = lines[:index] + replacement + lines[index + 1:]
            try:
                audit(module, '\n'.join(altered))
            except ValueError:
                continue
            raise ValueError(f'Accepted corrupted report for {name}')
    return len(lines)


def check(output):
    records = output.splitlines()
    if len(records) != 2192:
        raise ValueError('Unexpected grouping inventory')
    lines = iter(records)
    total = 0
    for size in range(3):
        for system in combinations(range(16), size):
            for visible, hidden in product(range(4), repeat=2):
                safe, bad = enumerate_safe(system, visible, hidden)
                answers = [3 if bits in safe else 0 for bits in range(16)]
                *request, witnesses = decode_record(next(lines), 1, 2)
                if request != [list(system), visible, hidden, answers]:
                    raise ValueError('Unexpected grouping decision stream')
                required = {(profile(first), profile(second)) for table in bad
                            for first, second in (table, table[::-1])}
                for record in witnesses:
                    rows = [record[2:4], record[4:]]
                    masks = tuple(map(profile, rows))
                    if tuple(record[:2]) != masks or masks not in required or witness_table(rows) not in bad:
                        raise ValueError('Invalid or duplicate closure witness')
                    required.remove(masks)
                    total += 1
                if required:
                    raise ValueError('Missing closure witness')
    print(f'{total} ordered profile witnesses validated')


if __name__ == '__main__':
    inventory = {**AUDITS, **EXTRA}
    if len(inventory) != 12 or sum(len(names.split()) for _, names in inventory.values()) != 51:
        raise ValueError('Unexpected proof inventory')
    seen = {}

    def exercise(module, reports):
        if module in seen:
            raise ValueError(f'Repeated module: {module}')
        seen[module] = challenge(module, reports)

    check(run(DRIVER, EXTRA, after_audit=exercise))
    if seen != {module: len(names.split()) for module, (_, names) in inventory.items()}:
        raise ValueError('Incomplete compiler audit')
    print('51 proof reports; 204 mutations rejected; 35072 closure, graph and direct row decisions agree')
