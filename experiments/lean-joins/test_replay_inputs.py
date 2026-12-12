"""Offline wire and source controls. Binding success is not proof success."""

import json
from pathlib import Path
import unittest

from replay_inputs import Rejected, bind, decode, digest


FIXTURES = Path(__file__).resolve().parents[2] / 'crates/kumosql-prover/tests/fixtures'
BEFORE = 'SELECT o.id FROM orders o LEFT JOIN (SELECT k FROM dim GROUP BY k) d ON o.k = d.k'
AFTER = 'SELECT o.id FROM orders o'
SCHEMA = {'dim': [['k', 'INT64']], 'orders': [['id', 'INT64'], ['k', 'INT64']]}


class BindingTests(unittest.TestCase):
    def setUp(self):
        self.raw = (FIXTURES / 'grouped_left_certificate.json').read_bytes()

    def test_equivalent_encodings(self):
        compact = json.dumps(decode(self.raw), sort_keys=True, separators=(',', ':')).encode()
        expected = bind(BEFORE, AFTER, SCHEMA, self.raw)
        self.assertEqual(expected[0], ('join', 1, 0))
        self.assertEqual(bind(BEFORE, AFTER, SCHEMA, compact), expected)

    def test_invalid_wire(self):
        for raw in (self.raw + b'!', b'\xff', b'[' * 2000, self.raw + b' ' * 16384,
                    self.raw.replace(b'{', b'{"format_version":1,', 1)):
            with self.assertRaises(Rejected):
                bind(BEFORE, AFTER, SCHEMA, raw)

    def test_unsigned_fields(self):
        compact = json.dumps(decode(self.raw), separators=(',', ':')).encode()
        for field in (b'"Derived":0', b'"right_column":0'):
            self.assertIn(field, compact)
            for number in (b'false', b'0.0', b'-1', b'4294967296', b'null', b'-0'):
                with self.subTest(field=field, number=number), self.assertRaises(Rejected):
                    bind(BEFORE, AFTER, SCHEMA, compact.replace(field, field[:-1] + number))

    def test_digest_only_changes(self):
        for key, before, after, schema in [
            ('grouped_left', BEFORE, AFTER, SCHEMA),
            ('filter', 'SELECT id FROM orders WHERE k > 10 AND k > 5',
             'SELECT id FROM orders WHERE k > 10', {'orders': SCHEMA['orders']}),
        ]:
            raw = (FIXTURES / (key + '_certificate.json')).read_bytes()
            bind(before, after, schema, raw)
            for field in ('before_sha256', 'after_sha256', 'schema_sha256'):
                changed = decode(raw)
                changed[field] = digest('different')
                with self.subTest(key=key, field=field), self.assertRaises(Rejected):
                    bind(before, after, schema, json.dumps(changed).encode())

    def test_rehashed_wrong_source(self):
        for before in (BEFORE.replace('o.k', 'o.id'), BEFORE.replace(' GROUP BY k', ''),
                       BEFORE.replace('o.id', 'd.k'), BEFORE.replace('LEFT', 'INNER')):
            changed = dict(decode(self.raw), before_sha256=digest(before))
            with self.assertRaises(Rejected):
                bind(before, AFTER, SCHEMA, json.dumps(changed).encode())

    def test_rehashed_wrong_layout(self):
        schema = dict(SCHEMA, orders=list(reversed(SCHEMA['orders'])))
        fingerprint = digest(json.dumps(schema, sort_keys=True, separators=(',', ':')))
        changed = dict(decode(self.raw), schema_sha256=fingerprint)
        with self.assertRaises(Rejected):
            bind(BEFORE, AFTER, schema, json.dumps(changed).encode())

    def test_unknown_or_ambiguous_tags(self):
        for rule in ('Unknown', {'Unknown': {'column': 0}},
                     {'GroupedInt64Unique': {'right_column': 0, 'extra': 0}}):
            changed = decode(self.raw)
            changed['steps'][0]['rule'] = rule
            with self.assertRaises(Rejected):
                bind(BEFORE, AFTER, SCHEMA, json.dumps(changed).encode())
        for premise in ('Unknown', {'Derived': 0, 'Observation': 0}, {'Unknown': 0}):
            changed = decode(self.raw)
            changed['steps'][1]['premises'][-1] = premise
            with self.assertRaises(Rejected):
                bind(BEFORE, AFTER, SCHEMA, json.dumps(changed).encode())

    def test_step_authority_deferred(self):
        changed = decode(self.raw)
        changed['steps'][1]['premises'][-1] = {'Observation': 0}
        _, steps = bind(BEFORE, AFTER, SCHEMA, json.dumps(changed).encode())
        self.assertEqual(steps[1]['premises'][-1], {'Observation': 0})
