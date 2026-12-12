"""Generate Lean obligations for fixed local synthetic fixtures only."""

import json
import subprocess
import sys

from replay_inputs import Rejected, bind, decode, digest, require
from replay_mutations import mutations
from test_replay_inputs import AFTER, BEFORE, FIXTURES, SCHEMA


def tag(value):
    if isinstance(value, str):
        return '.' + value[0].lower() + value[1:]
    name, argument = next(iter(value.items()))
    if isinstance(argument, dict):
        argument = next(iter(argument.values()))
    return f'{tag(name)} {argument}'


def step_term(step):
    premises = ', '.join(map(tag, step['premises']))
    return f"⟨{tag(step['rule'])}, {step['version']}, [{premises}]⟩"


def terms(before, after, schema, raw):
    facts, steps = bind(before, after, schema, raw)
    wire = decode(raw)
    layout = json.dumps(schema, sort_keys=True, separators=(',', ':'))
    hashes = f'⟨"{digest(before)}", "{digest(after)}", "{digest(layout)}"⟩'
    claimed = ', '.join('"' + wire[key + '_sha256'] + '"' for key in ('before', 'after', 'schema'))
    order = '("orders", [("id", "INT64"), ("k", "INT64")])'
    if facts[0] == 'join':
        source = f'.groupedLeft "dim" {facts[1]} {facts[2]}'
        target = '.scan'
        tables = f'[("dim", [("k", "INT64")]), {order}]'
    else:
        _, column, first, second = facts
        source = f'.conjunction ⟨{column}, {first}⟩ ⟨{column}, {second}⟩'
        target = f'.filter ⟨{column}, {first}⟩'
        tables = f'[{order}]'
    inputs = (f'⟨⟨"orders", 0, "id", {source}⟩, ⟨"orders", 0, "id", {target}⟩, '
              f'{tables}, {hashes}, true, true, false, false⟩')
    proof = ', '.join(map(step_term, steps))
    claim = f'⟨1, ⟨{claimed}⟩, true, true, [{proof}]⟩'
    return inputs, claim


def lean_cases(key):
    common = {
        'invalid-step-version-0', 'invalid-step-version-1', 'invalid-Assumption',
        'invalid-Observation', 'invalid-CandidateCondition', 'invalid-missing-support',
        'invalid-missing-comparison', 'invalid-self-cycle', 'invalid-dangling',
        'invalid-premise-order', 'invalid-forward-cycle', 'invalid-step-order', 'invalid-column',
    }
    if key == 'grouped_left':
        return {'join-' + name for name in common | {'invalid-step-version-2', 'invalid-skipped-match-bound'}}
    return {'filter-' + name for name in common | {'false-stronger-second', 'unsupported-equal'}}


def generate():
    lines = ['import Replay', 'open JoinTrial.Replay']
    for key, before, after, schema, count in [
        ('grouped_left', BEFORE, AFTER, SCHEMA, 32),
        ('filter', 'SELECT id FROM orders WHERE k > 10 AND k > 5',
         'SELECT id FROM orders WHERE k > 10', {'orders': SCHEMA['orders']}, 31),
    ]:
        raw = (FIXTURES / (key + '_certificate.json')).read_bytes()
        inputs, claim = terms(before, after, schema, raw)
        lines.extend([f'def {key}Input : Inputs := {inputs}',
                      f'def {key}Claim : Certificate := {claim}',
                      f'theorem {key}Accepted : check {key}Input {key}Claim = true := by decide',
                      f'theorem {key}Sound (db : Database) : observe db true {key}Input.before = '
                      f'observe db true {key}Input.after := check_sound {key}Accepted db',
                      f'#print axioms {key}Sound'])
        cases = list(mutations(before, after, schema, decode(raw)))
        require(len(cases) == len({case[0] for case in cases}) == count)
        checked = set()
        for name, source, target, layout, proof in cases:
            try:
                inputs, claim = terms(source, target, layout, json.dumps(proof).encode())
            except Rejected:
                continue
            lines.append(f'example : check {inputs} {claim} = false := by decide')
            checked.add(name)
        require(checked == lean_cases(key))
        print(f'{key}: {count - len(checked)} adapter rejections, {len(checked)} Lean negatives generated',
              file=sys.stderr)
    return '\n'.join(lines) + '\n'


if __name__ == '__main__':
    try:
        source = generate().encode('utf-8')
        if sys.argv[1:] == ['--check']:
            result = subprocess.run(['lean', '-DwarningAsError=true', '--stdin'], input=source)
            sys.exit(result.returncode)
        if sys.argv[1:]:
            sys.exit('Usage: replay_trial.py [--check]')
        sys.stdout.buffer.write(source)
    except Rejected:
        sys.exit('Synthetic input or corpus validation failed')
