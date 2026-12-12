"""Cross-check three-slot Lean search and repairs against independent closure."""

from ast import literal_eval
from itertools import combinations, permutations
import os
from pathlib import Path
import re
import subprocess
from tempfile import TemporaryDirectory


HERE = Path(__file__).resolve().parent
AUDITS = {
    'HiddenKeys': ('', 'extend lengths commute exactLaw clean shrink minimum'),
    'RetainedKeys': ('Retained.', 'augmented safe_iff choices_iff discover_iff'),
    'DependencyDecision': ('Dependency.', 'result_iff transport countermodel decision'),
    'DependencyRepairs': ('Dependency.', 'strengthen repairs_iff necessary isolates'),
}
DRIVER = '''import DependencyRepairs
open HiddenKeys HiddenKeys.Dependency
def sets := Retained.choices (List.finRange 3)
def rules : Facts 3 := (List.finRange 3).flatMap fun output =>
  (sets.filter fun inputs => !inputs.contains output).map fun inputs => (inputs, [output])
def unary := rules.filter fun fact => fact.1.length == 1
#eval show IO Unit from do
  for facts in Retained.choices rules do
    let answers := sets.tail.flatMap fun visible => sets.tail.map fun hidden =>
      match search facts visible hidden with
      | none => 8
      | some mask => mask.foldl (fun (acc : Nat) (slot : Fin 3) => acc + 2 ^ slot.val) 0
    IO.println (facts, answers)
  for known in Retained.choices unary do
    for visible in sets.tail do
      for hidden in sets.tail do
        let certified := (repairs known unary visible hidden).map fun extra =>
          (extra, extra.map fun fact =>
            match search (known ++ withoutFact extra fact) visible hidden with
            | none => [3]
            | some mask => mask.map Fin.val)
        IO.println (known, visible, hidden, certified)
'''


def audit(module, output):
    namespace, names = AUDITS[module]
    pending = {'HiddenKeys.' + namespace + name for name in names.split()}
    for line in output.splitlines():
        independent = 'HiddenKeys.Dependency.Guarded.Profiles.Closure.closed'
        if independent in pending and line == f"'{independent}' does not depend on any axioms":
            pending.remove(independent)
            continue
        match = re.fullmatch(r"'([^']+)' depends on axioms: \[([^\]]+)\]", line)
        if not match or match[1] not in pending or match[1] == independent:
            raise ValueError(line)
        dependencies = match[2].split(', ')
        if len(dependencies) != len(set(dependencies)) or not set(dependencies) <= {
            'propext', 'Classical.choice', 'Quot.sound'
        }:
            raise ValueError(line)
        pending.remove(match[1])
    if pending:
        raise ValueError(f'Missing audits: {pending}')


def closure(facts, visible):
    reached = set(visible)
    while True:
        added = {target for inputs, target in facts if inputs <= reached} - reached
        if not added:
            return reached
        reached.update(added)


def record(line):
    if not re.fullmatch(r'[0-9(), \[\]]+', line):
        raise ValueError('Unexpected token in dependency record')
    value = literal_eval(line)
    if type(value) is not tuple or repr(value) != line:
        raise ValueError('Noncanonical dependency record')
    return value


def slots(values):
    if type(values) is not list or any(type(slot) is not int or slot not in range(3) for slot in values):
        raise ValueError('Invalid slot list')
    result = frozenset(values)
    if len(result) != len(values):
        raise ValueError('Repeated slot')
    return result


def decode(facts):
    if type(facts) is not list or any(type(fact) is not tuple for fact in facts):
        raise ValueError('Invalid fact list')
    decoded = set()
    for inputs, outputs in facts:
        target, = slots(outputs)
        decoded.add((slots(inputs), target))
    if len(decoded) != len(facts):
        raise ValueError('Repeated fact')
    return frozenset(decoded)


def subsets(values):
    for size in range(len(values) + 1):
        yield from map(frozenset, combinations(values, size))


def check_deletions(known, visible, hidden, raw, masks):
    extra = decode(raw)
    if type(masks) is not list:
        raise ValueError('Invalid mask list')
    for fact, values in zip(raw, masks, strict=True):
        removed, = decode([fact])
        mask = slots(values)
        if not visible <= mask or hidden <= mask:
            raise ValueError('Deletion does not separate the projected bags')
        violated = {rule for rule in known | extra if rule[0] <= mask and rule[1] not in mask}
        if violated != {removed} or removed in known:
            raise ValueError('Deletion does not isolate the removed premise')
    return extra


def check(output):
    columns = range(3)
    rules = {(inputs, target) for inputs in subsets(columns) for target in columns
             if target not in inputs}
    unary = {(frozenset([source]), target) for source, target in permutations(columns, 2)}
    keys = [frozenset(slot for slot in columns if mask & (4 >> slot)) for mask in range(1, 8)]
    decisions = set(subsets(rules))
    requests = {(known, visible, hidden) for known in subsets(unary)
                for visible in keys for hidden in keys}
    rejected = total_repairs = deletions = 0
    lines = output.splitlines()
    if len(lines) != 4096 + 3136:
        raise ValueError('Incomplete or extra output')
    for line in lines[:4096]:
        raw, answers = record(line)
        facts = decode(raw)
        decisions.remove(facts)
        if type(answers) is not list or len(answers) != 49:
            raise ValueError('Incomplete decision block')
        for index, answer in enumerate(answers):
            visible, hidden = keys[index // 7], keys[index % 7]
            expected = hidden <= closure(facts, visible)
            if type(answer) is not int or not 0 <= answer <= 8 or (answer == 8) != expected:
                raise ValueError(('decision', facts, visible, hidden, answer))
            if not expected:
                mask = {slot for slot in columns if answer & (1 << slot)}
                if not visible <= mask or hidden <= mask or closure(facts, mask) != mask:
                    raise ValueError(('invalid countermodel', facts, visible, hidden, mask))
                rejected += 1
    for line in lines[4096:]:
        raw, request = record(line)
        if type(request) is not tuple or type(request[1]) is not tuple:
            raise ValueError('Invalid repair request')
        left, (right, answers) = request
        if type(answers) is not list or any(type(answer) is not tuple for answer in answers):
            raise ValueError('Invalid repair list')
        known, visible, hidden = decode(raw), slots(left), slots(right)
        requests.remove((known, visible, hidden))
        sufficient = {extra for extra in subsets(unary) if hidden <= closure(known | extra, visible)}
        minimal = {extra for extra in sufficient if not any(other < extra for other in sufficient)}
        checked = {check_deletions(known, visible, hidden, extra, masks) for extra, masks in answers}
        if len(answers) != len(minimal) or checked != minimal:
            raise ValueError(('repairs', known, visible, hidden, answers))
        total_repairs += len(answers)
        deletions += sum(map(len, checked))
    if decisions or requests or (rejected, total_repairs, deletions) != (12288, 3832, 1584):
        raise ValueError('Inventory or totals changed')
    print('200704 decisions, 12288 countermodels, 3832 repairs across 3136 requests matched;',
          '1584 deletion witnesses verified')


def controls():
    for invalid in ([False], [1.0], [0, 0], [3], [-1], (0,), '0'):
        for fact in ((invalid, [1]), ([1], invalid)):
            try:
                decode([fact])
            except ValueError:
                continue
            raise AssertionError(f'Accepted malformed fact: {fact}')
    for line in ('([], [-0])', '([], [True])', '([], [0.0])', '([], [0]) # ignored', '([], [0],)'):
        try:
            record(line)
        except ValueError:
            continue
        raise AssertionError(f'Accepted malformed record: {line}')


def main():
    controls()
    with TemporaryDirectory() as modules:
        def lean(*args, source=None):
            result = subprocess.run(['lean', '-j1', '-DwarningAsError=true', *args], cwd=HERE,
                                    env=dict(os.environ, LEAN_PATH=modules), input=source,
                                    encoding='utf8', stdout=subprocess.PIPE)
            if result.returncode:
                raise RuntimeError(result.stdout[:2000])
            return result.stdout

        for module in AUDITS:
            audit(module, lean('-o', str(Path(modules) / (module + '.olean')), module + '.lean'))
        check(lean('--stdin', source=DRIVER))


if __name__ == '__main__':
    main()
