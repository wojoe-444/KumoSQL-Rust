"""Compare contract-wide key discovery against direct nullable row pairs."""

from itertools import combinations, permutations, product

from replay_closure import EXTRA, challenge
from replay_policies import (COMMON, decode_record, enumerate_safe, profile, project,
                             rule_holds, run, witness_table)


MODULES = {**EXTRA, 'ContractKeys': ('Dependency.Guarded.Profiles.ContractKeys.',
           'absence_first uniqueKey_iff mandatory_iff reachable ordered_mem greedy_mem fixed_key normalized unique_family certified safe_iff monotone exact_keys deletion')}
MIXED = '''
#eval show IO Unit from do
  let mixed : Rules 3 := [([], [0], [1, 2]), ([], [1, 2], [0])]
  let cycle : Rules 3 := [([], [0], [1]), ([], [1], [2]), ([], [2], [0])]
  let shared : Rules 3 := [([], [0], [1]), ([], [1], [0])]
  let orders : List (Slots 3) := [[0,1,2], [0,2,1], [1,0,2], [1,2,0], [2,0,1], [2,1,0]]
  for (label, rules) in [(0, mixed), (1, cycle), (2, shared)] do
    let family := ContractKeys.discover (fun _ => true) rules [] [0, 1, 2]
    let selected := orders.map (ContractKeys.orderedGreedy (fun _ => true) rules [] [0, 1, 2])
    let required := ContractKeys.mandatory (fun _ => true) rules [] [0, 1, 2]
    let unique := ContractKeys.uniqueKey (fun _ => true) rules [] [0, 1, 2]
    IO.println s!"[[{label}],0,7,{orders},{selected},{family},{required},[{unique.toNat}]]"
'''
DRIVER = 'import ContractKeys' + COMMON.split('        let graph :=')[0] + '''        let answers := (List.range 16).map fun bits =>
          let policy := fun flags => bits.testBit (indexOfMask flags)
          let repeated := (slots hidden).reverse ++ slots hidden
          let keys := ContractKeys.discover policy rules (slots visible) repeated
          let chosen := ContractKeys.greedy policy rules (slots visible) repeated
          let backwards := ContractKeys.orderedGreedy policy rules (slots visible) repeated (slots hidden).reverse
          let required := ContractKeys.mandatory policy rules (slots visible) repeated
          let selections := [chosen, backwards, required].map fun key => key.map fun slot => Int.ofNat slot.val
          let unique := ContractKeys.uniqueKey policy rules (slots visible) repeated
          [selections ++ [[Int.ofNat unique.toNat]]] ++ keys.map fun key => key.map fun slot =>
            let reduced := slots visible ++ ContractKeys.dropSlot key slot
            match Closure.explain rules reduced repeated policy with
            | none => []
            | some pair => [Int.ofNat slot.val] ++ cells (Prod.fst ∘ pair) ++ cells (Prod.snd ∘ pair)
        IO.println s!"[{system},{visible},{hidden},{answers}]"
''' + MIXED


def check_orders(line, label):
    rows = list(product((-1, 0, 1), repeat=3))
    differences = []
    for left, right in combinations(rows, 2):
        same = [left[slot] == right[slot] for slot in range(3)]
        legal = (same[0] == all(same[1:]), same[0] == same[1] == same[2], same[0] == same[1])[label]
        if legal:
            differences.append({slot for slot in range(3) if not same[slot]})
    minimal = []
    for size in range(4):
        for key in combinations(range(3), size):
            if all(diff.intersection(key) for diff in differences) and not any(
                    set(other).issubset(key) for other in minimal):
                minimal.append(list(key))
    pinned = ([[0], [1, 2]], [[0], [1], [2]], [[0, 2], [1, 2]])
    if minimal != pinned[label]:
        raise ValueError('Unexpected three-column reference family')
    *identity, orders, selected, family, required, unique = decode_record(line, 2, 2, 2, 1, 1)
    if identity != [[label], 0, 7] or orders != list(map(list, permutations(range(3)))):
        raise ValueError('Wrong three-column order inventory')
    intersection = [slot for slot in range(3) if all(slot in key for key in minimal)]
    if required != intersection or unique != [int(len(minimal) == 1)]:
        raise ValueError('Wrong three-column mandatory slots or uniqueness')
    expected = [min(minimal, key=lambda key: tuple(slot in key for slot in order)) for order in orders]
    if selected != expected or sorted(family) != minimal or any(key not in selected for key in minimal):
        raise ValueError('Wrong reachable key family')
    if label == 1 and [1] in (selected[0], selected[-1]):
        raise ValueError('Forward and reverse should miss the middle key')


def repairs(system, visible, hidden):
    policies = {kept: enumerate_safe(system, visible | kept, hidden)[0]
                for kept in (0, 2, 1, 3) if kept & hidden == kept}
    for bits in range(16):
        valid = [kept for kept, safe in policies.items() if bits in safe]
        yield [[slot for slot in range(2) if kept & (1 << slot)] for kept in valid
               if not any(other != kept and other & kept == other for other in valid)]


def check_key(system, visible, hidden, bits, key, records):
    if len(records) != len(key):
        raise ValueError('Missing or extra deletion')
    kept = sum(1 << slot for slot in key)
    for slot, record in zip(key, records):
        if len(record) != 5 or record[0] != slot:
            raise ValueError('Wrong deletion identity')
        table = witness_table([record[1:3], record[3:]])
        if not all(bits & (1 << profile(row)) for row in table):
            raise ValueError('Forbidden profile')
        if not all(rule_holds(code, *table) for code in system):
            raise ValueError('Guarded dependency violation')
        reduced = visible | (kept ^ (1 << slot))
        counts = [len({project(row, mask) for row in table})
                  for mask in (visible | hidden, visible | kept, reduced)]
        if counts != [2, 2, 1]:
            raise ValueError('Deletion does not collapse exactly one group')


def controls():
    valid = [0, -1, -1, 0, -1]
    check_key((), 0, 1, 3, [0], [valid])
    for system, bits, records in (
        ((), 3, []), ((), 3, [valid, valid]), ((), 3, [[1, *valid[1:]]]),
        ((), 1, [valid]), ((0,), 3, [valid]), ((), 3, [[0, -1, -1, 1, -1]]),
        ((), 3, [[0, -1, -1, -1, -1]]), ((), 15, [[0, -1, -1, 0, 0]]),
    ):
        try:
            check_key(system, 2, 1, bits, [0], records)
        except ValueError:
            continue
        raise ValueError('Accepted invalid deletion control')


def check(output):
    actual = output.splitlines()
    if len(actual) != 2195:
        raise ValueError('Unexpected grouping inventory')
    for label in (2, 1, 0):
        check_orders(actual.pop(), label)
    lines = iter(actual)
    witnesses = 0
    unique_count = 0
    for size in range(3):
        for system in combinations(range(16), size):
            for visible, hidden in product(range(4), repeat=2):
                *identity, answers = decode_record(next(lines), 4)
                if identity != [list(system), visible, hidden] or len(answers) != 16:
                    raise ValueError('Unexpected grouping request')
                for bits, keys in enumerate(repairs(system, visible, hidden)):
                    expected = [min(keys, key=lambda key: tuple(slot in key for slot in order))
                                for order in ((0, 1), (1, 0))]
                    required = [slot for slot in range(2) if all(slot in key for key in keys)]
                    unique = int(len(keys) == 1)
                    if answers[bits][:1] != [[*expected, required, [unique]]] or any(key not in expected for key in keys):
                        raise ValueError('Wrong greedy selection, mandatory slots or uniqueness')
                    unique_count += unique
                    if len(answers[bits]) != len(keys) + 1:
                        raise ValueError('Missing or extra minimal key')
                    for key, records in zip(keys, answers[bits][1:]):
                        check_key(system, visible, hidden, bits, key, records)
                        witnesses += len(records)
    if witnesses != 8716:
        raise ValueError('Unexpected deletion witness count')
    if unique_count != 34981:
        raise ValueError('Unexpected unique family count')
    print(f'{unique_count} unique families; {35072 - unique_count} with alternatives')


if __name__ == '__main__':
    controls()
    check(run(DRIVER, MODULES, after_audit=challenge))
    print('35072 minimal key families agree; 8716 legal deletion witnesses checked')
