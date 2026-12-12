"""Audit the generated theorem reports independently of the Lean exit status."""

import subprocess
import unittest
from unittest.mock import patch

from replay_rust import corpus
from replay_mutations import mutations
from replay_trial import Rejected, audit, check, expected_rejections, generate


class TrialTests(unittest.TestCase):
    def setUp(self):
        self.join = "'grouped_leftSound' depends on axioms: [propext, Classical.choice, Quot.sound]"
        self.filter = "'filterSound' depends on axioms: [propext]"
        self.reports = [f"'{name}' does not depend on any axioms\n" for name in sorted(expected_rejections())]
        self.reports.extend(f"'{name}' does not depend on any axioms\n" for name in (
            'grouped_leftDriftAccepted', 'grouped_leftDriftUnpinned', 'filterDriftAccepted', 'filterDriftUnpinned'))
        self.valid = self.join + '\n' + self.filter + '\n' + ''.join(self.reports)

    def test_complete(self):
        audit(self.valid)
        audit(''.join(self.reports) + self.filter + '\r\n' + self.join)

    def test_swapped_stale_bindings(self):
        def swapped(*args):
            first, second, *rest = mutations(*args)
            return [(first[0], *second[1:]), (second[0], *first[1:]), *rest]

        self.assertEqual(len(corpus()), 77)
        with patch('replay_trial.mutations', swapped):
            for runner in (generate, corpus):
                with self.subTest(runner=runner), self.assertRaises(Rejected):
                    runner()

    def test_each_control_required_once_without_axioms(self):
        self.assertEqual(len(self.reports), 46)
        for report in self.reports:
            for replacement in ('', report * 2, report.replace('does not depend on any axioms',
                                                               'depends on axioms: [propext]')):
                with self.subTest(report=report, replacement=replacement), self.assertRaises(Rejected):
                    audit(self.valid.replace(report, replacement))

    def test_fail_closed(self):
        for output in ('', self.join, self.filter, self.valid + self.filter,
                       self.valid.replace('filterSound', 'filterAccepted'),
                       self.valid.replace('Quot.sound', 'sorryAx'),
                       self.valid.replace('propext', 'propext, propext'),
                       self.valid + 'unexpected'):
            with self.subTest(output=output), self.assertRaises(Rejected):
                audit(output)

    @patch('replay_trial.subprocess.run')
    def test_both_gates_required(self, run):
        for status, output in ((1, self.valid), (0, self.join), (0, self.valid + 'extra')):
            run.return_value = subprocess.CompletedProcess([], status, stdout=output.encode())
            with self.subTest(status=status, output=output), self.assertRaises(Rejected):
                check(b'')
