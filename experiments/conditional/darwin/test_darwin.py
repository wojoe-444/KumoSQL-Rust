import unittest
from unittest.mock import patch

import run
from proof import audit
from search import Branch, Fact, Relation, expand, grammar, mine


class DarwinTests(unittest.TestCase):
    def test_sql_matching(self):
        tables = {"a": [None, None, 1, 1], "b": [1, 2]}
        self.assertTrue(Fact("a", "b").holds(tables))
        self.assertFalse(Fact("b", "a").holds(tables))
        self.assertFalse(Fact("a").holds(tables))
        self.assertTrue(Fact("a").holds({"a": [None, None, 1]}))
        self.assertEqual(Relation("a", "*", "b").rows(tables), [1, 1])
        probe = [(None, 0), (1, 1), (1, 1)]
        for mode, result in [("inner", {1: 4}), ("outer", {0: 1, 1: 4}),
                             ("semi", {1: 2}), ("anti", {0: 1})]:
            self.assertEqual(Branch(mode, Relation("a")).execute(probe, tables), result)

    def test_total_alone_would_miss_a_counterexample(self):
        _, first = mine("ab", ((law, None) for law in grammar()))
        seed = first[0][1]
        lhs, rhs = seed.compare([(0, 10), (1, 20)], {"a": [0], "b": [1]})
        self.assertEqual(lhs.total(), rhs.total())
        self.assertNotEqual(lhs, rhs)
        self.assertEqual(list(expand([])), [])
        self.assertEqual(len(list(expand([seed]))), 30)

    def test_audit_is_complete_and_closed(self):
        line = "'seed' depends on axioms: [propext]"
        self.assertEqual(audit(line, ["seed"]), {"seed": ["propext"]})
        for bad in ("", line + "\n" + line, line.replace("propext", "unapproved")):
            with self.assertRaises(RuntimeError):
                audit(bad, ["seed"])

    def test_rejected_seed_never_breeds(self):
        with patch.object(run, "invoke", return_value=unittest.mock.Mock(
                returncode=0, stdout="Lean (version 4.24.0,")), \
                patch.object(run, "check", side_effect=RuntimeError("rejected")), \
                patch.object(run, "expand") as expand_spy:
            with self.assertRaisesRegex(RuntimeError, "rejected"):
                run.discover(None)
            expand_spy.assert_not_called()


if __name__ == "__main__":
    unittest.main()
