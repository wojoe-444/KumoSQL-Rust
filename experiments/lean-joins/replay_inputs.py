"""Trusted, deliberately narrow source adapter for the offline #171 trial.

Binding alone never establishes equivalence. The Lean checker must validate
the steps against the independently extracted facts, including threshold order.
"""

import hashlib
import json
import re


class Rejected(ValueError):
    """Unsupported or inconsistent synthetic input; never include source text."""


def require(condition):
    if not condition:
        raise Rejected()


def unique_object(pairs):
    result = dict(pairs)
    require(len(result) == len(pairs))
    return result


def reject_number(_):
    raise Rejected()


def natural(token):
    require(not token.startswith('-') and len(token) <= 10)
    return int(token)


def decode(raw):
    require(type(raw) is bytes and len(raw) <= 16384)
    try:
        return json.loads(raw.decode('utf-8'), object_pairs_hook=unique_object,
                          parse_int=natural, parse_float=reject_number, parse_constant=reject_number)
    except (ValueError, RecursionError):
        raise Rejected() from None


def digest(text):
    return hashlib.sha256(text.encode('ascii')).hexdigest()


def unsigned(value, bits):
    require(type(value) is int and 0 <= value < 2**bits)


def validate_step(step):
    require(type(step) is dict and set(step) == {'rule', 'premises', 'version'})
    unsigned(step['version'], 16)
    rule = step['rule']
    if type(rule) is str:
        require(rule in ('RemoveWeakerConjunct', 'RemoveUnusedLeftJoin'))
    else:
        require(type(rule) is dict and len(rule) == 1)
        name, params = next(iter(rule.items()))
        field = {'Int64GreaterImplies': 'column', 'GroupedInt64Unique': 'right_column',
                 'AtMostOneMatch': 'left_column'}.get(name)
        require(field is not None and type(params) is dict and set(params) == {field})
        unsigned(params[field], 32)
    require(type(step['premises']) is list and len(step['premises']) <= 8)
    for premise in step['premises']:
        if type(premise) is str:
            require(premise in ('Before', 'After', 'Schema', 'Comparison'))
        else:
            require(type(premise) is dict and len(premise) == 1)
            kind, index = next(iter(premise.items()))
            require(kind in ('Derived', 'Observation', 'Assumption', 'CandidateCondition'))
            unsigned(index, 32)


def bind(before, after, schema, raw):
    """Return source facts and untrusted steps, not an acceptance verdict."""
    certificate = decode(raw)
    require(type(certificate) is dict and set(certificate) == {
        'format_version', 'before_sha256', 'after_sha256', 'schema_sha256',
        'compare_names', 'ignore_row_order', 'steps',
    })
    require(type(certificate['format_version']) is int and certificate['format_version'] == 1)
    require(certificate['compare_names'] is True and certificate['ignore_row_order'] is True)
    require(type(certificate['steps']) is list and 1 <= len(certificate['steps']) <= 3)
    for step in certificate['steps']:
        validate_step(step)
    require(all(type(sql) is str and sql.isascii() and len(sql) <= 512 for sql in (before, after)))
    require(certificate['before_sha256'] == digest(before))
    require(certificate['after_sha256'] == digest(after))

    layout = {'orders': [['id', 'INT64'], ['k', 'INT64']]}
    if after == 'SELECT o.id FROM orders o':
        require(before == 'SELECT o.id FROM orders o LEFT JOIN '
                '(SELECT k FROM dim GROUP BY k) d ON o.k = d.k')
        layout['dim'] = [['k', 'INT64']]
        facts = ('join', 1, 0)
    else:
        prefix = 'SELECT id FROM orders WHERE k > '
        match = re.fullmatch(prefix + r'(0|[1-9][0-9]{0,18}) AND k > (0|[1-9][0-9]{0,18})', before)
        require(match is not None and after == prefix + match[1])
        strong, weak = map(int, match.groups())
        require(max(strong, weak) < 2**63)
        facts = ('filter', 1, strong, weak)

    require(schema == layout)
    require(certificate['schema_sha256'] == digest(json.dumps(layout, sort_keys=True, separators=(',', ':'))))
    return facts, certificate['steps']
