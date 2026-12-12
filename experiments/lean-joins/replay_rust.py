"""Exercise the public Rust checker offline on the checkpoint-three corpus."""

import json
from pathlib import Path
import shutil
import subprocess
from tempfile import TemporaryDirectory

from replay_inputs import Rejected, bind, decode, digest, require
from replay_trial import FIXTURES, controls, examples, expected_stages


def audit(lines):
    common = {'invalid-step-order', 'unsupported-payload-type', 'false-payload',
              'false-output-name', 'unsupported-order', 'unsupported-backslash'}
    unsupported = {'join-' + name for name in common | {
        'false-ungrouped', 'false-inner', 'false-right-payload'}}
    unsupported |= {'filter-' + name for name in common | {
        'false-stronger-second', 'false-weaker-retained', 'false-other-column',
        'unsupported-reversed', 'unsupported-equal'}}
    names = set(expected_stages('grouped_left')) | set(expected_stages('filter'))
    require(len(names) == 75 and len(unsupported) == 20 and unsupported <= names)
    expected = {'grouped_left accepted', 'filter accepted'}
    expected.update(name + ' unsupported' for name in unsupported)
    expected.update(name + ' invalid' for name in names - unsupported)
    for key in ('grouped_left', 'filter'):
        expected.add(key + '-caller-names invalid')
        expected.update(f'{key}-caller-{option} unsupported' for option in ('order', 'syntax', 'ties'))
    require(len(lines) == len(expected) and set(lines) == expected)


def corpus():
    requests = []
    for key, before, after, schema, count in examples():
        proof = decode((FIXTURES / (key + '_certificate.json')).read_bytes())
        original = before, after, schema, proof
        requests.append((key, *original))
        cases, digests = controls(key, *original)
        require(len(cases) == count and len(digests) == 6)
        require({row[0] for row in cases + digests} == set(expected_stages(key)))
        requests.extend(cases + digests)
    require(len(requests) == len({row[0] for row in requests}) == 77)
    require(len({json.dumps(row[1:], sort_keys=True) for row in requests}) == 77)
    return requests


def wire_controls():
    requests = []
    expected = set()
    for key, before, after, schema, _ in examples():
        raw = (FIXTURES / (key + '_certificate.json')).read_bytes().decode('ascii')
        proof = decode(raw.encode('ascii'))
        positional = list(proof.values())
        altered = [*positional]
        altered[1] = '0' * 64
        require(altered[1] != proof['before_sha256'] and positional[1] == proof['before_sha256'])
        steps = proof['steps']
        step_array = {**proof, 'steps': [list(steps[0].values()), *steps[1:]]}
        compact = json.dumps(proof, separators=(',', ':'))
        boundary = compact.rjust(16384)
        cases = [
            ('original', raw, True, 'accepted'),
            ('boundary', boundary, True, 'accepted'),
            ('oversize', ' ' + boundary, False, 'accepted'),
            ('array', json.dumps(positional), False, 'accepted'),
            ('array-stale', json.dumps(altered), False, 'invalid'),
            ('step-array', json.dumps(step_array), False, 'accepted'),
            ('duplicate', '{"format_version":1,' + compact[1:], False, 'decode-rejected'),
            ('extra', '{"extra":1,' + compact[1:], False, 'decode-rejected'),
            ('float', json.dumps({**proof, 'format_version': 1.0}), False, 'decode-rejected'),
        ]
        require(len({wire for _, wire, _, _ in cases}) == 9)
        for label, wire, binds, outcome in cases:
            try:
                bind(before, after, schema, wire.encode('ascii'))
            except Rejected:
                require(not binds)
            else:
                require(binds)
            name = f'{key}-wire-{label}'
            requests.append((name, before, after, schema, wire, digest(wire)))
            expected.add(f'{name} {outcome}')
    require(len(requests) == len(expected) == 18)
    return requests, expected


def run(requests):
    here = Path(__file__).resolve().parent
    root = here.parents[1]
    prover = json.dumps((root / 'crates/kumosql-prover').as_posix(), ensure_ascii=False)
    with TemporaryDirectory() as directory:
        project = Path(directory)
        shutil.copyfile(root / 'Cargo.lock', project / 'Cargo.lock')
        shutil.copyfile(here / 'replay_rust.rs', project / 'main.rs')
        (project / 'Cargo.toml').write_text(f'''[workspace]
[package]
name = "synthetic-replay-trial"
version = "0.0.0"
edition = "2021"
publish = false
[[bin]]
name = "synthetic-replay-trial"
path = "main.rs"
[dependencies]
kumosql-prover = {{ path = {prover} }}
serde_json = "1"
sha2 = "0.10"
''', encoding='utf-8')
        controls_raw, expected = wire_controls()
        encoded = []
        for *fields, proof in requests:
            wire = json.dumps(proof)
            encoded.append((*fields, wire, digest(wire)))
        lines = subprocess.run(
            ['cargo', 'run', '--quiet', '--offline', '-j1'], cwd=project,
            input=json.dumps(encoded + controls_raw), stdout=subprocess.PIPE, text=True, check=True,
        ).stdout.splitlines()
        require(len(lines) >= len(expected) and set(lines[-len(expected):]) == expected)
        return lines[:-len(expected)]


if __name__ == '__main__':
    audit(run(corpus()))
    print('Rust replay including caller controls: 2 accepted, 57 invalid, 26 unsupported')
    print('Separate raw JSON probes: 18 checked; 6 Rust acceptances outside adapter scope')
