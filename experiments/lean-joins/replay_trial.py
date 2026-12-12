"""Generate Lean obligations for fixed local synthetic fixtures only."""

import json
import re
import subprocess
import sys

from replay_inputs import Rejected, bind, decode, digest, require
from replay_mutations import digest_mutations, mutations

DIGESTS = ('before_sha256', 'after_sha256', 'schema_sha256')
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


def terms(before, after, schema, raw, claimed=None):
    """Bind raw, then emit typed terms. ``claimed`` serves only digest controls:
    it replaces claimed fingerprints after the original bytes bind, so Lean's
    own guard must reject without relying on the adapter's."""
    facts, steps = bind(before, after, schema, raw)
    wire = decode(raw)
    if claimed is not None:
        require(set(claimed) <= set(DIGESTS))
        wire.update(claimed)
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


def expected_stages(key):
    """Map every case name to the stage that must reject it.

    ``adapter`` and ``lean`` apply to the existing corpus. Digest controls
    must be rejected twice, independently: ``adapter+lean``.
    """
    lean = {
        'invalid-step-version-0', 'invalid-step-version-1', 'invalid-Assumption',
        'invalid-Observation', 'invalid-CandidateCondition', 'invalid-missing-support',
        'invalid-missing-comparison', 'invalid-self-cycle', 'invalid-dangling',
        'invalid-premise-order', 'invalid-forward-cycle', 'invalid-step-order', 'invalid-column',
    }
    adapter = {
        'invalid-stale-before', 'invalid-stale-after', 'invalid-stale-schema',
        'invalid-compare_names', 'invalid-ignore_row_order', 'invalid-format-version',
        'invalid-no-steps', 'invalid-reordered-layout', 'unsupported-payload-type',
        'false-payload', 'false-output-name', 'unsupported-order', 'unsupported-backslash',
    }
    if key == 'grouped_left':
        prefix = 'join-'
        lean |= {'invalid-step-version-2', 'invalid-skipped-match-bound'}
        adapter |= {'invalid-right-ordinal', 'false-ungrouped', 'false-inner', 'false-right-payload'}
    else:
        prefix = 'filter-'
        lean |= {'false-stronger-second', 'unsupported-equal'}
        adapter |= {'false-weaker-retained', 'false-other-column', 'unsupported-reversed'}
    digests = {f'digest-{kind}-{field.removesuffix("_sha256")}'
               for kind in ('flip', 'swap') for field in DIGESTS}
    require(not (lean & adapter))
    stages = {name: 'lean' for name in lean} | {name: 'adapter' for name in adapter}
    stages |= {name: 'adapter+lean' for name in digests}
    return {prefix + name: stage for name, stage in stages.items()}


def rejection_name(name):
    require(re.fullmatch('[a-zA-Z0-9_-]+', name))
    return 'reject_' + name.replace('-', '_')


def expected_rejections():
    names = {rejection_name(name) for key in ('grouped_left', 'filter')
             for name, stage in expected_stages(key).items() if stage.endswith('lean')}
    require(len(names) == 42)
    return names


def examples():
    return [
        ('grouped_left', BEFORE, AFTER, SCHEMA, 32),
        ('filter', 'SELECT id FROM orders WHERE k > 10 AND k > 5',
         'SELECT id FROM orders WHERE k > 10', {'orders': SCHEMA['orders']}, 31),
    ]


def controls(key, before, after, schema, proof):
    fingerprints = {
        'grouped_left': 'f9916e337e8c8a2981b5dbcdfdcbea4b4add136e6635782754bdb219cd4b98c3',
        'filter': 'c3df3cf6beda0f8e5bbc7d3e44f2280d95ea45c2660eeab4e5af6570bd02b660',
    }
    cases = list(mutations(before, after, schema, proof))
    digests = list(digest_mutations(before, after, schema, proof))
    ordered = sorted(cases + digests, key=lambda row: row[0])
    require(digest(json.dumps(ordered, sort_keys=True, separators=(',', ':'))) == fingerprints[key])
    return cases, digests


def generate():
    lines = ['import TrialPins', 'open JoinTrial.Replay']
    for key, before, after, schema, count in examples():
        raw = (FIXTURES / (key + '_certificate.json')).read_bytes()
        inputs, claim = terms(before, after, schema, raw)
        lines.extend([f'def {key}Input : Inputs := {inputs}',
                      f'def {key}Claim : Certificate := {claim}',
                      f'theorem {key}Accepted : check {key}Input {key}Claim = true := by decide',
                      f'theorem {key}Pinned : {key}Input = {key}Pin := rfl',
                      f'theorem {key}DriftAccepted : check (changedProjection {key}Input) {key}Claim = true := by decide',
                      f'theorem {key}DriftUnpinned : changedProjection {key}Input ≠ {key}Pin := changed_ne {key}Pin rfl',
                      f'#print axioms {key}DriftAccepted',
                      f'#print axioms {key}DriftUnpinned',
                      f'theorem {key}Sound (db : Database) : observe db true {key}Pin.before = '
                      f'observe db true {key}Pin.after := check_sound '
                      f'(inputs := {key}Pin) (claim := {key}Claim) ({key}Pinned ▸ {key}Accepted) db',
                      f'#print axioms {key}Sound'])
        def stage(name, source, target, layout, proof, claimed=None):
            try:
                inputs, claim = terms(source, target, layout, proof, claimed)
            except Rejected:
                return 'adapter'
            theorem = rejection_name(name)
            lines.extend([f'theorem {theorem} : check {inputs} {claim} = false := by decide',
                          f'#print axioms {theorem}'])
            return 'lean'

        original = decode(raw)
        cases, digest_cases = controls(key, before, after, schema, decode(raw))
        require(len(cases) == len({case[0] for case in cases}) == count)
        observed = {name: stage(name, source, target, layout, json.dumps(proof).encode())
                    for name, source, target, layout, proof in cases}
        for name, source, target, layout, proof in digest_cases:
            # Independently confirm a digest-only change of valid inputs.
            changed = {field for field in original if proof.get(field) != original[field]}
            require((source, target, layout) == (before, after, schema) and set(proof) == set(original)
                    and len(changed) == 1 and changed <= set(DIGESTS) and name not in observed)
            field, = changed
            _, kind, label = name.rsplit('-', 2)
            require(field == label + '_sha256')
            replacement = proof[field]
            if kind == 'flip':
                require(isinstance(replacement, str) and len(replacement) == 64
                        and set(replacement) <= set('0123456789abcdef')
                        and sum(old != new for old, new in zip(original[field], replacement)) == 1)
            else:
                require(kind == 'swap' and replacement in {original[key_name] for key_name in DIGESTS
                                                           if key_name != field})
            claimed = {field: proof[field] for field in DIGESTS}
            observed[name] = (stage(name, source, target, layout, json.dumps(proof).encode()) + '+'
                              + stage(name, before, after, schema, raw, claimed))
        require(observed == expected_stages(key))
        rejected = sum(value == 'adapter' for value in observed.values())
        print(f'{key}: {rejected} adapter rejections, {count - rejected} Lean negatives generated; '
              f'{len(digest_cases)} digest-only adapter rejections with Lean obligations generated',
              file=sys.stderr)
    return '\n'.join(lines) + '\n'


def audit(output):
    pending = {'grouped_leftSound', 'filterSound'}
    controls = expected_rejections() | {key + suffix for key in ('grouped_left', 'filter')
                                        for suffix in ('DriftAccepted', 'DriftUnpinned')}
    for line in output.splitlines():
        negative = re.fullmatch(r"'([^']+)' does not depend on any axioms", line)
        if negative:
            require(negative[1] in controls)
            controls.remove(negative[1])
            continue
        match = re.fullmatch(r"'([^']+)' depends on axioms: \[([^\]]+)\]", line)
        require(match is not None and match[1] in pending)
        dependencies = match[2].split(', ')
        require(len(dependencies) == len(set(dependencies))
                and set(dependencies) <= {'propext', 'Classical.choice', 'Quot.sound'})
        pending.remove(match[1])
    require(not pending and not controls)


def check(source):
    result = subprocess.run(['lean', '-j1', '-DwarningAsError=true', '--stdin'],
                            input=source, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    require(result.returncode == 0)
    audit(result.stdout.decode('utf-8', errors='replace'))
    sys.stdout.buffer.write(result.stdout)


if __name__ == '__main__':
    try:
        source = generate().encode('utf-8')
        if sys.argv[1:] == ['--check']:
            check(source)
            sys.exit(0)
        if sys.argv[1:]:
            sys.exit('Usage: replay_trial.py [--check]')
        sys.stdout.buffer.write(source)
    except Rejected:
        sys.exit('Synthetic input, corpus, Lean check or axiom audit failed')
