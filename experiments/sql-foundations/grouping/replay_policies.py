"""Compare Lean policy discovery with direct two-column table enumeration."""

from itertools import combinations, product
import json
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
from unittest.mock import patch

from replay_dependencies import AUDITS, HERE, audit


EXTRA = {
    'GuardedDependencies': ('Dependency.Guarded.', 'retained agrees witness reduction'),
    'NullProfiles': ('Dependency.Guarded.Profiles.', 'covers encoded witness decision'),
    'WeakestPolicy': ('Dependency.Guarded.Profiles.', 'contains_safe synthesis obstruction'),
    'PolicyGraph': ('Dependency.Guarded.Profiles.Graph.', 'reuse prune synthesized exact_witness'),
}
COMMON = '''
open HiddenKeys.Dependency HiddenKeys.Dependency.Guarded HiddenKeys.Dependency.Guarded.Profiles
def slots (bits : Nat) : Slots 2 := (List.finRange 2).filter fun slot => bits.testBit slot.val
def indexOfMask (flags : Mask 2) : Nat := (flags 0).toNat + 2 * (flags 1).toNat
def ruleOf (code : Nat) : Slots 2 × Slots 2 × Slots 2 :=
  let output := code % 2
  (slots (code / 4), slots (if code.testBit 1 then 2 - output else 0), slots (output + 1))
def cells (row : Row 2) := (List.ofFn row).map fun cell => cell.getD (-1)
#eval show IO Unit from do
  let codes := List.range 16
  let systems := [[]] ++ codes.map (fun code => [code]) ++ codes.flatMap fun first =>
    (codes.filter (first < ·)).map fun second => [first, second]
  for system in systems do
    let rules := system.map ruleOf
    for visible in List.range 4 do
      for hidden in List.range 4 do
        let graph := Graph.edges rules (slots visible) (slots hidden)
'''
DRIVER = 'import PolicyGraph' + COMMON + '''        let diagonal := Graph.loops graph
        let answers := (List.range 16).map fun policy =>
          (graph.find? (Graph.allowed (fun flags => policy.testBit (indexOfMask flags)))).isNone.toNat
        let unionBits := (List.range 4).map fun mask =>
          (Graph.candidate diagonal (fun slot => mask.testBit slot.val)).toNat
        let rows := match Graph.solve graph with
          | none => []
          | some pair => [cells (Prod.fst ∘ pair), cells (Prod.snd ∘ pair)]
        IO.println s!"[{system},{visible},{hidden},{answers},{unionBits},{rows}]"
'''


ROWS = tuple(product((-1, 0, 1), repeat=2))


def profile(row):
    return sum(1 << slot for slot, value in enumerate(row) if value != -1)


def rule_holds(code, first, second):
    guard, kind = divmod(code, 4)
    output = kind % 2
    if guard & profile(first) & profile(second) != guard:
        return True
    if kind >= 2 and first[1 - output] != second[1 - output]:
        return True
    return first[output] == second[output]


def project(row, bits):
    return tuple(value for slot, value in enumerate(row) if bits & (1 << slot))


def enumerate_safe(system, visible, hidden):
    bad = set()
    for first, second in combinations(ROWS, 2):
        if not all(rule_holds(code, first, second) for code in system):
            continue
        table = (first, second)
        if len({project(row, visible | hidden) for row in table}) > len({project(row, visible) for row in table}):
            bad.add(table)
    safe = [policy for policy in range(16) if not any(
        all(policy & (1 << profile(row)) for row in table) for table in bad)]
    return safe, bad


def witness_table(rows):
    states = {(-1, -1), (-1, 0), (0, -1), (0, 0), (0, 1)}
    if len(rows) != 2 or any(len(row) != 2 for row in rows) or not set(zip(*rows)) <= states:
        raise ValueError('Witness outside the five-state alphabet')
    return tuple(sorted(map(tuple, rows)))


def check_record(system, visible, hidden, answers, union_bits, witness):
    safe, bad = enumerate_safe(system, visible, hidden)
    greatest = [policy for policy in safe if all(other & policy == other for other in safe)]
    expected = [int(policy in safe) for policy in range(16)]
    union = [int(any(policy & (1 << mask) for policy in safe)) for mask in range(4)]
    if answers != expected or union_bits != union or bool(greatest) == bool(witness):
        raise ValueError('Incorrect safety, envelope or greatest-policy result')
    if witness:
        table = witness_table(witness)
        if table not in bad or not all(union[profile(row)] for row in table):
            raise ValueError('Invalid obstruction')


def decode_record(line, *depths):
    def integer(token):
        if token == '-0':
            raise ValueError('Unexpected signed zero')
        return int(token)

    def matches(value, depth):
        if depth == 0:
            return type(value) is int
        return isinstance(value, list) and all(matches(item, depth - 1) for item in value)

    fields = json.loads(line, parse_int=integer)
    shape = (1, 0, 0, *depths)
    if not isinstance(fields, list) or len(fields) != len(shape) or not all(
            matches(field, depth) for field, depth in zip(fields, shape)):
        raise ValueError('Expected arrays of integers with the prescribed nesting')
    return fields


def check(output):
    requests = {(system, visible, hidden) for size in range(3)
                for system in combinations(range(16), size) for visible, hidden in product(range(4), repeat=2)}
    conflicts = 0
    for line in output.splitlines():
        system, visible, hidden, answers, union, witness = decode_record(line, 1, 1, 2)
        request = tuple(system), visible, hidden
        if request not in requests:
            raise ValueError(f'Duplicate or unexpected request: {request}')
        requests.remove(request)
        check_record(system, visible, hidden, answers, union, witness)
        conflicts += bool(witness)
    if requests:
        raise ValueError(f'Missing {len(requests)} requests')
    if conflicts != 395:
        raise ValueError('Obstruction count changed')
    print(f'2192 requests, 35072 policy decisions, {conflicts} obstructions verified')


def controls():
    for token in ('false', 'true', '-0', '0.0', '0e0', 'NaN', 'null', '{}', '"0"', '[]'):
        try:
            decode_record(f'[[],0,0,[{token}],[],[]]', 1, 1, 2)
        except ValueError:
            continue
        raise AssertionError(f'Accepted malformed decision: {token}')
    for token in ('null', '{}', 'false', '0', '""', '[0]'):
        try:
            decode_record(f'[[],0,0,[],[],{token}]', 1, 1, 2)
        except ValueError:
            continue
        raise AssertionError(f'Accepted malformed witness: {token}')
    answers = [int(not (policy & 5 and policy & 10)) for policy in range(16)]
    valid = [[4], 0, 1, answers, [1] * 4, [[-1, -1], [0, -1]]]
    check_record(*valid)
    for index, replacement in [(0, [8]), (3, [1] * 16), (4, [0] * 4), (5, []),
                               (5, [[0, -1], [1, -1]]), (5, [[-1, -1], [1, -1]])]:
        altered = valid.copy()
        altered[index] = replacement
        try:
            check_record(*altered)
        except ValueError:
            continue
        raise ValueError(f'Accepted altered field {index}')


def run(driver, extra, *, after_audit=None):
    with TemporaryDirectory() as modules, patch.dict(AUDITS, extra):
        def lean(*args, source=None):
            result = subprocess.run(['lean', '-j1', '-DwarningAsError=true', *args], cwd=HERE,
                                    env=dict(os.environ, LEAN_PATH=modules), input=source,
                                    encoding='utf8', stdout=subprocess.PIPE)
            if result.returncode:
                raise RuntimeError(result.stdout[:2000])
            return result.stdout

        for module in ('HiddenKeys', 'RetainedKeys', 'DependencyDecision', *extra):
            output = lean('-o', str(Path(modules) / (module + '.olean')), module + '.lean')
            reports = output.replace(',\n ', ', ')
            audit(module, reports)
            if after_audit is not None:
                after_audit(module, reports)
        return lean('--stdin', source=driver)


if __name__ == '__main__':
    controls()
    check(run(DRIVER, EXTRA))
