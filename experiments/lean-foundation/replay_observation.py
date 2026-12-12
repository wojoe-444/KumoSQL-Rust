"""Rebuild the observation proofs and check separating witnesses offline."""

import argparse
import os
from pathlib import Path
import re
import shutil
import subprocess
from tempfile import TemporaryDirectory

from discover_observation import discover
from replay import audit


HERE = Path(__file__).resolve().parent
INPUTS = ['../lean-joins/Join', '../lean-joins/NullTruth', '../lean-joins/Count',
          '../lean-joins/BagUnion', 'Rows', 'TrialBridge',
          '../sql-foundations/bags/BagObservation', '../sql-foundations/errors/GuardedErrors',
          'ObservationBridge', 'GuardBridge', 'DistinctBridge', 'MinimalObservation']
EXPECTED = '''inner_hides_null left_keeps_null visible_perm empty_parent_keys left_observation_iff
drops_iff universal_removal_iff restrict_iff guard_removal_iff distinct_collision presence_filter
guarded_left padding_error matched_error_masks support_controls support_restrict_iff
distinct_removal_iff Search.minimum Search.attained'''.split()
PRELUDE = '''import ObservationBridge
import MinimalObservation
open Foundation JoinTrial.GuardedErrors
def padded := leftJoin (some : Nat → Option Nat) some [0] []
def mixed := leftJoin (some : Nat → Option Nat) some [0, 1] [1]
def gate (row : Joined Nat Nat) : Eval := some (present row)
def bad (_ : Joined Nat Nat) : Eval := none
'''
CLAIMS = [
    'whereBag (guarded gate bad) padded = some []',
    'whereBag (eagerAnd gate bad) padded = none',
    'whereBag (guarded gate bad) mixed = none',
    '(mixed.map (fun _ => 0)).length = 2',
    '(mixed.map (fun _ => 0)).eraseDups = [0]',
    '(mixed.map Prod.fst).eraseDups = [0, 1]',
]


def run(lean, scratch):
    env = {**os.environ, 'LEAN_PATH': str(scratch)}
    env.pop('LEAN_SRC_PATH', None)

    def check(*args, source='', status=0):
        result = subprocess.run([lean, '-j1', '-DwarningAsError=true', *args], cwd=scratch,
                                env=env, input=source, encoding='utf-8', capture_output=True,
                                timeout=90, check=False)
        if result.returncode != status or result.stderr:
            raise RuntimeError(result.stdout + result.stderr)
        return result.stdout

    for module in INPUTS:
        path = HERE / (module + '.lean')
        shutil.copyfile(path, scratch / path.name)
        check('-o', path.stem + '.olean', path.name)
    names = ['Foundation.' + name for name in EXPECTED]
    queries = ''.join(f'#print axioms {name}\n' for name in names)
    output = check('--stdin', source=PRELUDE + queries)
    audit(output, names)
    print(output, end='')
    inferred = check('--stdin', source=discover())
    audit(inferred, ['inferred_bag', 'inferred_support'])
    print(inferred, end='')
    for sign in ['', '¬ ']:
        examples = ''.join(f'example : {sign}({claim}) := by decide\n' for claim in CLAIMS)
        output = check('--stdin', source=PRELUDE + examples, status=int(bool(sign)))
        if not sign:
            if output:
                raise RuntimeError(output)
            continue
        errors = re.findall(r'^<stdin>:(\d+):\d+: error: Tactic `decide` proved that the proposition$',
                            output, re.M)
        start = len(PRELUDE.splitlines()) + 1
        if (sorted(map(int, errors)) != list(range(start, start + len(CLAIMS)))
                or output.count('error:') != len(CLAIMS) or output.count('is false') != len(CLAIMS)):
            raise RuntimeError(f'unexpected mutation diagnostics: {output}')
    print(f'{len(names)} audits; {len(CLAIMS)} controls and their negations checked')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--lean', type=Path, required=True)
    args = parser.parse_args()
    with TemporaryDirectory(prefix='kumo-observation-') as directory:
        run(args.lean.resolve(strict=True), Path(directory).resolve())
