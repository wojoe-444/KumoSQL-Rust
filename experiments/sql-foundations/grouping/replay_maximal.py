"""Compare maximal mask policies and concrete extension witnesses with strict supersets."""

from itertools import combinations, product

from replay_policies import COMMON, EXTRA, decode_record, enumerate_safe, profile, run, witness_table


MODULES = {**EXTRA, 'MaximalPolicies': (
    'Dependency.Guarded.Profiles.Graph.', 'exhaustive represented alternatives_iff excluded transfer')}
DRIVER = 'import MaximalPolicies' + COMMON + '''        let masks := Graph.masks 2
        let records := (Graph.alternatives graph).map fun policy =>
          let bits := ((masks.filter policy).map fun mask => 2 ^ indexOfMask mask).sum
          let failures := masks.filterMap fun mask => do
            if policy mask then none else
              let pair ← Graph.explain graph policy mask
              return [Int.ofNat (indexOfMask mask)] ++ cells (Prod.fst ∘ pair) ++ cells (Prod.snd ∘ pair)
          [[Int.ofNat bits]] ++ failures
        IO.println s!"[{system},{visible},{hidden},{records}]"
'''


def check_record(system, visible, hidden, records):
    safe, bad = enumerate_safe(system, visible, hidden)
    pending = {policy for policy in safe if not any(
        policy != other and policy & other == policy for other in safe)}
    sizes = [policy.bit_count() for policy in pending]
    witnesses = 0
    for header, *failures in records:
        policy, = header
        pending.remove(policy)
        missing = {mask for mask in range(4) if not policy & (1 << mask)}
        for mask, *cells in failures:
            missing.remove(mask)
            table = witness_table((cells[:2], cells[2:]))
            profiles = set(map(profile, table))
            if table not in bad or mask not in profiles or any(
                    other != mask and not policy & (1 << other) for other in profiles):
                raise ValueError('Invalid extension witness')
            for candidate in range(16):
                if candidate & policy == policy:
                    admitted = all(candidate & (1 << flag) for flag in profiles)
                    if admitted != bool(candidate & (1 << mask)):
                        raise ValueError('Incorrect witness transfer')
            witnesses += 1
        if missing:
            raise ValueError('Missing extension witnesses')
    if pending:
        raise ValueError('Missing maximal policies')
    return len(safe), len(sizes), witnesses, len(set(sizes)) > 1, len(sizes) - sizes.count(max(sizes))


def check(output):
    pending = {(system, visible, hidden) for size in range(3)
               for system in combinations(range(16), size) for visible, hidden in product(range(4), repeat=2)}
    counts = []
    for line in output.splitlines():
        system, visible, hidden, records = decode_record(line, 3)
        pending.remove((tuple(system), visible, hidden))
        counts.append(check_record(system, visible, hidden, records))
    totals = tuple(map(sum, zip(*counts)))
    if pending or len(counts) != 2192 or totals != (26901, 2822, 2930, 66, 72):
        raise ValueError(f'Unexpected inventory: {len(counts)}, {totals}')
    print(f'{len(counts)} requests, {totals[1]} maximal policies, {totals[2]} witnesses verified')


def controls():
    records = [[[5], [1, -1, -1, 0, -1], [3, -1, -1, 0, 0]],
               [[10], [0, -1, -1, 0, -1], [2, -1, 0, 0, -1]]]
    check_record([4], 0, 1, records)
    records[0][1][3] = 1
    try:
        check_record([4], 0, 1, records)
    except ValueError:
        pass
    else:
        raise AssertionError('Accepted noncanonical extension witness')
    for token in ('true', '1.0', '-0', 'null', '{}', '[1]'):
        try:
            decode_record(f'[[],0,0,[[[1],[0,-1,0,0,{token}]]]]', 3)
        except ValueError:
            continue
        raise AssertionError(f'Accepted malformed witness cell: {token}')


if __name__ == '__main__':
    controls()
    check(run(DRIVER, MODULES))
