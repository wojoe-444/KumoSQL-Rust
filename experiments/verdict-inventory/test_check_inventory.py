"""Controls for check_inventory.py (#179). Standard library only, offline.

Each test copies the files the inventory reads into a fresh temporary directory,
optionally mutates the copy, and runs the check there. Tracked files are never
edited. Run from anywhere:

    python -B -I experiments/verdict-inventory/test_check_inventory.py
"""

from __future__ import annotations

import copy
import importlib.util
import re
import shutil
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent

_spec = importlib.util.spec_from_file_location("check_inventory", HERE / "check_inventory.py")
ci = importlib.util.module_from_spec(_spec)
sys.modules["check_inventory"] = ci
_spec.loader.exec_module(ci)

INVENTORY = ci.load(HERE / "inventory.json")


def needed_files(inventory: dict) -> set[str]:
    files = {inventory["audit"]["file"]}
    src = REPO / inventory["scan"]["source_root"]
    files |= {p.relative_to(REPO).as_posix() for p in src.rglob("*.rs")}
    lean = REPO / inventory["lean"]["directory"]
    files |= {p.relative_to(REPO).as_posix() for p in lean.glob("*.lean")}

    files |= {p.relative_to(REPO).as_posix() for p in (REPO / "experiments/sql-foundations/behavior").glob("*.lean")}
    # Kernel bindings (`checker: kernel`) read the --kernel registry and the Lean around it.
    files.add(ci.KERNEL_REGISTRY)
    files |= {p.relative_to(REPO).as_posix() for p in (REPO / "experiments/sql-foundations/kernel").glob("*.lean")}

    def anchors(obj):
        if isinstance(obj, dict):
            if "file" in obj and "contains" in obj:
                yield obj["file"]
            for v in obj.values():
                yield from anchors(v)
        elif isinstance(obj, list):
            for v in obj:
                yield from anchors(v)

    files |= set(anchors(inventory))
    return files


class Copy:
    """A temporary copy of everything the inventory reads."""

    def __init__(self, inventory: dict = INVENTORY):
        self.dir = tempfile.TemporaryDirectory(prefix="verdict-inventory-")
        self.root = Path(self.dir.name)
        for rel in needed_files(inventory):
            target = self.root / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(REPO / rel, target)
        self.inventory = copy.deepcopy(inventory)

    def path(self, rel: str) -> Path:
        return self.root / rel

    def replace(self, rel: str, old: str, new: str, count: int = 1) -> None:
        p = self.path(rel)
        text = p.read_text(encoding="utf-8")
        if text.count(old) != count:
            raise AssertionError(f"mutation target found {text.count(old)} times in {rel}: {old!r}")
        p.write_text(text.replace(old, new), encoding="utf-8")

    def append(self, rel: str, text: str) -> None:
        p = self.path(rel)
        p.write_text(p.read_text(encoding="utf-8") + text, encoding="utf-8")

    def check(self) -> tuple[list[str], dict]:
        return ci.check(self.root, self.inventory)

    def close(self) -> None:
        self.dir.cleanup()


SRC = "crates/kumosql-prover/src/"
BEFORE_PROVE = "/// Prove two queries equivalent.\n"  # a top-level doc comment in equivalence.rs
BEFORE_FILTER = "pub fn filter_equivalent(a: &Expr, b: &Expr, facts: &PredicateFacts) -> Decision {\n"


class Controls(unittest.TestCase):
    def setUp(self) -> None:
        self.copy = Copy()

    def tearDown(self) -> None:
        self.copy.close()

    def problems(self) -> list[str]:
        problems, _ = self.copy.check()
        return problems

    def assertDetected(self, fragment: str) -> list[str]:
        problems = self.problems()
        self.assertTrue(any(fragment in p for p in problems), f"{fragment!r} not in {problems}")
        return problems

    def assertOnlyRouteChanged(self, route_id: str) -> None:
        problems = self.problems()
        self.assertEqual(len(problems), 1, problems)
        self.assertIn(f"ROUTE CHANGED {route_id} ", problems[0])

    # ---------------------------------------------------------------- positive controls

    def test_unmodified_copy_is_clean_and_not_vacuous(self) -> None:
        problems, stats = self.copy.check()
        self.assertEqual(problems, [])
        sources = self.copy.path(SRC)
        excluded = ["exact/lean.rs", "logic/lean.rs", "plan/tests.rs", "search/lean.rs"]
        expected = sum(path.is_file() and path.relative_to(sources).as_posix() not in excluded
                       for path in sources.rglob("*.rs"))
        self.assertGreaterEqual(expected, 32)
        self.assertEqual(stats["source_files_scanned"], expected)
        self.assertEqual(stats["test_only_files"], excluded)
        self.assertEqual(stats["token_occurrences"], 62)
        self.assertEqual(stats["excluded_spellings"], {"XS-DECISION-HOLDS": 6})
        self.assertEqual(stats["public_success_producers"], 7)
        self.assertEqual(stats["paths"], 9)
        self.assertEqual(stats["lean_path_level"], {"exact": 1, "partial": 8})
        self.assertEqual(stats["route_functions"], 65)
        self.assertEqual(stats["helpers"], {"pinned": 14})
        self.assertEqual(stats["exact_by_checker"], {"kernel": 2, "source-projection": 15})

    def test_prose_is_not_implementation_verification(self) -> None:
        ob = next(o for p in self.copy.inventory["paths"] for o in p["obligations"]
                  if o["id"] == "VP-03.O7")
        ob["lean"].update(level="exact", binding="All samples passed")
        self.assertDetected("no implementation correspondence checker registered")

    def test_replacing_a_lemma_with_a_definition_fails(self) -> None:
        self.copy.replace("experiments/sql-foundations/behavior/OrderedFormula.lean",
                          "theorem checked ", "def checked ")
        self.assertDetected("OrderedFormula.lean:checked not found")

    def test_test_modules_strings_and_comments_are_ignored(self) -> None:
        self.copy.replace(
            SRC + "equivalence.rs",
            "#[cfg(test)]\nmod tests {\n",
            "#[cfg(test)]\nmod tests {\n    fn planted() { let _ = EquivalenceStatus::Proven; }\n",
        )
        self.copy.replace(
            SRC + "equivalence.rs",
            "/// Outcomes of the prover.\n",
            "/// Outcomes of the prover. out.status = EquivalenceStatus::Proven;\n"
            "const _PLANTED: &str = \"out.status = EquivalenceStatus::Proven;\";\n",
        )
        self.assertEqual(self.problems(), [])

    def test_reflow_of_a_route_line_does_not_trigger(self) -> None:
        """Reviewer's M10: whitespace across lines is collapsed before hashing."""
        self.copy.replace(
            SRC + "smt.rs",
            "    let proof = static_proof(pl, pr, opts.schema, &proof_opts);\n",
            "    let proof =\n        static_proof(pl, pr, opts.schema, &proof_opts);\n",
        )
        self.assertEqual(self.problems(), [])

    def test_comment_and_layout_changes_in_a_route_do_not_trigger(self) -> None:
        self.copy.replace(
            SRC + "smt.rs",
            "    let plain = static_proof_with(l, r, schema, opts, false);\n",
            "    // a reviewer's note\n\n    let plain =   static_proof_with(l, r, schema, opts, false);\n",
        )
        self.assertEqual(self.problems(), [])

    # ---------------------------------------------------------------- new and changed success lines

    def test_new_unclassified_producer_is_detected(self) -> None:
        self.copy.replace(
            SRC + "equivalence.rs",
            "    if allow_fallback {\n",
            "    if opts.extended_syntax && l == r {\n"
            "        out.status = EquivalenceStatus::Proven; // shortcut\n"
            "    }\n"
            "    if allow_fallback {\n",
        )
        problems = self.assertDetected("UNCLASSIFIED T-SUCCESS occurrence at equivalence.rs:")
        self.assertTrue(any("fn prove_parsed" in p for p in problems), problems)

    def test_second_copy_of_a_classified_producer_is_detected(self) -> None:
        self.copy.replace(
            SRC + "equivalence.rs",
            "    if ls.is_empty() {\n        return EquivalenceResult::unknown(\"no statements\");\n    }\n",
            "    if ls.is_empty() {\n        let mut out = EquivalenceResult::unknown(\"no statements\");\n"
            "        out.status = EquivalenceStatus::Proven;\n        return out;\n    }\n",
        )
        self.assertDetected("OCC-EQ-SCRIPT: expected 1 occurrence(s), found 2")

    def test_conditional_mapped_to_proven_is_detected(self) -> None:
        self.copy.replace(
            SRC + "equivalence.rs",
            "SmtStatus::ProvenConditionally | SmtStatus::Unknown => EquivalenceStatus::Unknown,",
            "SmtStatus::ProvenConditionally => EquivalenceStatus::Proven,\n"
            "            SmtStatus::Unknown => EquivalenceStatus::Unknown,",
        )
        self.assertDetected("UNCLASSIFIED T-SUCCESS occurrence at equivalence.rs:")
        self.assertDetected("EX-CONDITIONAL: anchor not found")

    def test_new_success_enum_in_a_new_module_is_detected(self) -> None:
        self.copy.path(SRC + "shortcut.rs").write_text(
            "pub enum ShortcutVerdict {\n    Equivalent,\n    Unknown,\n}\n\n"
            "pub fn guess(a: &str, b: &str) -> ShortcutVerdict {\n"
            "    if a.len() == b.len() {\n        ShortcutVerdict::Equivalent\n"
            "    } else {\n        ShortcutVerdict::Unknown\n    }\n}\n",
            encoding="utf-8",
        )
        problems = self.problems()
        unclassified = [p for p in problems if p.startswith("UNCLASSIFIED") and "shortcut.rs" in p]
        self.assertEqual(len(unclassified), 2, problems)

    def test_success_spellings_are_detected(self) -> None:
        """Reviewer's M4, M5 and M16, plus `use ... as`, variant imports and bare Holds."""
        cases = {
            "Self::Proven (M4)": (
                SRC + "equivalence.rs", BEFORE_PROVE,
                "impl EquivalenceStatus {\n    pub fn ok() -> Self {\n        Self::Proven\n    }\n}\n\n" + BEFORE_PROVE,
                ["UNCLASSIFIED T-SUCCESS occurrence at equivalence.rs"],
            ),
            "split over lines (M5)": (
                SRC + "equivalence.rs", BEFORE_PROVE,
                "pub fn trust2(_l: &str) -> EquivalenceResult {\n"
                "    let mut out = EquivalenceResult::unknown(\"t\");\n"
                "    out.status = EquivalenceStatus::\n        Proven;\n    out\n}\n\n" + BEFORE_PROVE,
                ["UNCLASSIFIED T-SUCCESS occurrence at equivalence.rs"],
            ),
            "type alias (M16)": (
                SRC + "smt.rs", "/// The prover on parsed queries.\n",
                "type S = SmtStatus;\npub fn quick(l: &Query) -> SmtEquivalenceResult {\n"
                "    let mut r = SmtEquivalenceResult::unknown(\"q\");\n"
                "    if l.limit.is_none() {\n        r.status = S::Proven;\n    }\n    r\n}\n\n"
                "/// The prover on parsed queries.\n",
                ["UNCLASSIFIED T-ALIAS occurrence at smt.rs", "UNCLASSIFIED T-SUCCESS occurrence at smt.rs"],
            ),
            "use as": (
                SRC + "equivalence.rs", BEFORE_PROVE,
                "use crate::smt::SmtStatus as Answer;\n"
                "pub fn answer() -> Answer {\n    Answer::Proven\n}\n\n" + BEFORE_PROVE,
                ["UNCLASSIFIED T-ALIAS occurrence at equivalence.rs", "UNCLASSIFIED T-SUCCESS occurrence at equivalence.rs"],
            ),
            "variant import, bare variant": (
                SRC + "equivalence.rs", BEFORE_PROVE,
                "pub fn bare() -> EquivalenceStatus {\n    use EquivalenceStatus::*;\n    Proven\n}\n\n" + BEFORE_PROVE,
                ["UNCLASSIFIED T-ALIAS occurrence at equivalence.rs", "UNCLASSIFIED T-SUCCESS occurrence at equivalence.rs"],
            ),
            "bare Holds": (
                SRC + "logic.rs", BEFORE_FILTER,
                "pub fn always() -> Decision {\n    use Decision::*;\n    Holds\n}\n\n" + BEFORE_FILTER,
                ["UNCLASSIFIED T-ALIAS occurrence at logic.rs", "UNCLASSIFIED T-SUCCESS occurrence at logic.rs"],
            ),
        }
        for name, (rel, old, new, fragments) in cases.items():
            with self.subTest(name):
                c = Copy()
                try:
                    c.replace(rel, old, new)
                    problems, _ = c.check()
                    for fragment in fragments:
                        self.assertTrue(any(fragment in p for p in problems), f"{fragment!r} not in {problems}")
                finally:
                    c.close()

    def test_new_use_of_an_excluded_spelling_is_detected(self) -> None:
        """Decision::Holds is removed before matching, so its count is pinned instead."""
        self.copy.replace(
            SRC + "logic.rs", BEFORE_FILTER,
            "pub fn always() -> Decision {\n    Decision::Holds\n}\n\n" + BEFORE_FILTER,
        )
        problems = self.problems()
        self.assertTrue(any("EXCLUDED SPELLING XS-DECISION-HOLDS: expected 6 occurrence(s), found 7" in p for p in problems))
        self.assertDetected("ROUTE CHANGED RF-LOGIC-FILE")

    def test_static_proof_success_with_a_new_reason_is_detected(self) -> None:
        self.copy.replace(
            SRC + "smt.rs",
            'reason: "the canonical query structures match".into(),',
            'reason: "the canonical query structures match (fast path)".into(),',
        )
        self.assertDetected("UNCLASSIFIED T-STATIC-PROVEN occurrence at smt.rs:")
        self.assertDetected("STALE OCC-SMT-CANONICAL")

    def test_removed_producer_is_stale(self) -> None:
        self.copy.replace(
            SRC + "z3.rs",
            "            result.status = SmtStatus::Proven;\n",
            "",
        )
        self.assertDetected("STALE OCC-Z3-PROVEN")

    # ---------------------------------------------------------------- anchors and labels

    def test_source_anchor_drift_is_detected(self) -> None:
        self.copy.replace(
            SRC + "smt.rs",
            "\"a masked Dataform expression compiles to the same deterministic SQL on both sides\"",
            "\"masked expressions match\"",
        )
        self.assertDetected("VP-01: anchor not found")

    def test_trust_base_anchor_drift_is_detected(self) -> None:
        self.copy.replace(
            SRC + "sqlx.rs",
            "let key = content_sentinel(&item.original);",
            "let key = item.token.clone();",
        )
        self.assertDetected("TB-SQLX-MASK: anchor not found")

    def test_lean_result_rename_is_detected(self) -> None:
        self.copy.replace(
            "experiments/lean-joins/GuardedFilter.lean",
            "theorem where_left_eq_inner ",
            "theorem where_left_eq_inner_v2 ",
        )
        self.assertDetected("Lean result GuardedFilter.lean:where_left_eq_inner not found")

    def test_audit_row_removal_is_detected(self) -> None:
        self.copy.replace("docs/prover-rule-audit.md", "| R-REL-14 |", "| R-REL-14x |")
        self.assertDetected("audit row R-REL-14 not found")

    def test_one_lemma_never_makes_a_path_exact(self) -> None:
        paths = {p["id"]: p for p in self.copy.inventory["paths"]}
        paths["VP-03"]["lean_path_level"] = "exact"
        self.assertDetected("VP-03: lean_path_level exact disagrees with its obligations (partial)")

    def test_exact_requires_binding(self) -> None:
        paths = {p["id"]: p for p in self.copy.inventory["paths"]}
        ob = paths["VP-03"]["obligations"][6]
        self.assertEqual(ob["id"], "VP-03.O7")
        ob["lean"]["level"] = "exact"
        self.assertDetected("VP-03/VP-03.O7: exact correspondence needs a recorded binding")

    def binding(self, oid: str) -> dict:
        ob = next(o for p in self.copy.inventory["paths"] for o in p["obligations"] if o["id"] == oid)
        self.assertEqual(ob["lean"]["level"], "exact")
        return ob["lean"]["binding"]

    def test_exact_bindings_are_checked_not_vacuous(self) -> None:
        _, stats = self.copy.check()
        self.assertGreaterEqual(stats["lean_own_obligation_level"].get("exact", 0), 2)
        for oid in ("VP-01.O3", "VP-02.O3"):
            self.assertEqual(self.binding(oid)["checker"], "source-projection")

    def test_unbound_hypothesis_fails_exact(self) -> None:
        del self.binding("VP-02.O3")["statements"][0]["binders"]["order"]
        self.assertDetected("VP-02/VP-02.O3: binder order of parsed_iff is not bound")

    def test_new_hypothesis_in_the_statement_fails_exact(self) -> None:
        self.copy.replace("experiments/sql-foundations/behavior/DeadlineProof.lean",
                          "(v : Verdict) (k : Status) (ok : Success k) (start : q.installedAt ≤ n)\n"
                          "    (first_le : first ≤ n) (order : ∀ t ∈ readsAll ps, t ≤ n) :\n"
                          "    (identity s q first ps n v).status",
                          "(v : Verdict) (k : Status) (ok : Success k) (start : q.installedAt ≤ n)\n"
                          "    (first_le : first ≤ n) (order : ∀ t ∈ readsAll ps, t ≤ n) (late : n = 0) :\n"
                          "    (identity s q first ps n v).status")
        self.assertDetected("VP-01/VP-01.O3: binder late of identity_iff is not bound")

    def test_hypothesis_in_the_conclusion_fails_exact(self) -> None:
        """An antecedent of the conclusion is a hypothesis too: it cannot hide there."""
        self.copy.replace("experiments/sql-foundations/behavior/DeadlineProof.lean",
                          "    (first_le : first ≤ n) (order : ∀ t ∈ readsAll ps, t ≤ n) :\n"
                          "    (identity s q first ps n v).status",
                          "    (first_le : first ≤ n) (order : ∀ t ∈ readsAll ps, t ≤ n) :\n"
                          "    n = 0 → ((identity s q first ps n v).status")
        self.copy.replace("experiments/sql-foundations/behavior/DeadlineProof.lean",
                          "= k ↔ Live s q n ∧ v.status = k := by\n  rw [← parser_iff s q (.direct",
                          "= k ↔ Live s q n ∧ v.status = k) := by\n  rw [← parser_iff s q (.direct")
        self.assertDetected("VP-01/VP-01.O3: the conclusion of identity_iff has hypotheses ['n = 0']")
        # An arrow that meets an iff at depth zero is not read at all: it fails too.
        self.copy.replace("experiments/sql-foundations/behavior/DeadlineProof.lean",
                          "    n = 0 → ((identity s q first ps n v).status",
                          "    n = 0 → (identity s q first ps n v).status")
        self.copy.replace("experiments/sql-foundations/behavior/DeadlineProof.lean",
                          "= k ↔ Live s q n ∧ v.status = k) := by\n  rw [← parser_iff s q (.direct",
                          "= k ↔ Live s q n ∧ v.status = k := by\n  rw [← parser_iff s q (.direct")
        self.assertDetected("VP-01/VP-01.O3: cannot read the hypotheses of the conclusion of identity_iff")

    def test_bound_hypothesis_text_is_pinned(self) -> None:
        hyp = self.binding("VP-07.O4")["statements"][1]["hypotheses"][0]
        self.assertEqual(hyp["text"], "RustScript.routinesMatch l r = true")
        hyp["text"] = "RustScript.routinesMatch r l = true"
        self.assertDetected("VP-07/VP-07.O4: the conclusion of routines_sound has hypotheses")

    def test_bound_hypothesis_needs_a_role(self) -> None:
        self.binding("VP-07.O4")["statements"][1]["hypotheses"][0]["role"] = "input"
        self.assertDetected("hypothesis 'RustScript.routinesMatch l r = true' of routines_sound is not bound")

    def test_proposition_is_not_an_input(self) -> None:
        self.binding("VP-01.O3")["statements"][0]["binders"]["start"] = {
            "role": "input", "meaning": "The installation reading."}
        self.assertDetected("binder start of identity_iff is a hypothesis, not an input")

    def test_premise_needs_a_trusted_primitive(self) -> None:
        self.binding("VP-01.O3")["statements"][0]["binders"]["start"]["trust"] = "reviewed"
        self.assertDetected("premise start of identity_iff names no trusted primitive")

    def test_statement_must_be_about_the_projection(self) -> None:
        self.copy.replace("experiments/sql-foundations/behavior/RustDeadline.lean",
                          "Generated with --deadline", "Written by hand")
        self.assertDetected("projection ../sql-foundations/behavior/RustDeadline.lean is not generated")

    def test_projection_must_be_regenerated(self) -> None:
        self.copy.replace("experiments/proof-coverage/check_admission.py",
                          'DEADLINE: "--deadline"', 'DEADLINE: "--deadline-old"')
        self.assertDetected("projection RustDeadline.lean is not regenerated by check_admission.py")

    def test_statement_must_be_cited(self) -> None:
        self.binding("VP-02.O3")["statements"][0]["name"] = "trace_limit"
        self.assertDetected("statement trace_limit is not a cited Lean result")

    def test_route_function_must_serve_the_path(self) -> None:
        self.binding("VP-02.O3")["route_functions"].append("RF-DYNAMIC")
        self.assertDetected("route function RF-DYNAMIC is not pinned for VP-02")

    # ------------------------------------------------- tier 3: kernel bindings (PLAN.md)

    KERNEL_SOURCE = "crates/kumosql-prover/src/demo_kernel.rs"

    def kernel_fixture(self) -> dict:
        """Rebind VP-02.O3 to a generated kernel module, a proof and a production call."""
        c = self.copy
        c.path(self.KERNEL_SOURCE).write_text("pub fn decide(a: bool) -> bool { a }\n", encoding="utf-8")
        out = "experiments/sql-foundations/kernel/DemoKernel.lean"
        c.path(out).parent.mkdir(parents=True, exist_ok=True)
        c.path(out).write_text(ci.KERNEL_HEADER.format(self.KERNEL_SOURCE) +
                               "\ndef DemoKernel.decide (a : Bool) : Bool := a\n", encoding="utf-8")
        c.path("experiments/sql-foundations/kernel/DemoProofs.lean").write_text(
            "import DemoKernel\n\ntheorem decide_id (a : Bool) : DemoKernel.decide a = a := rfl\n\n"
            "#print axioms decide_id\n", encoding="utf-8")
        c.append(SRC + "closed.rs", "\nfn kernel_demo(a: bool) -> bool { demo_kernel::decide(a) }\n")
        # Extend the real registry: VP-02.O1 and O2 are bound to the closed kernel.
        registry = ci.json.loads(c.path(ci.KERNEL_REGISTRY).read_text(encoding="utf-8"))
        registry["modules"].append({"source": self.KERNEL_SOURCE, "output": out})
        registry["mutations"].append({"source": self.KERNEL_SOURCE, "old": "{ a }", "new": "{ !a }",
                                      "theorem": "decide_id"})
        c.path(ci.KERNEL_REGISTRY).write_text(ci.json.dumps(registry), encoding="utf-8")
        ob = next(o for p in c.inventory["paths"] for o in p["obligations"] if o["id"] == "VP-02.O3")
        ref = {"file": "../sql-foundations/kernel/DemoProofs.lean", "name": "decide_id"}
        binding = ob["lean"]["binding"]
        ob["lean"]["refs"] = [ref]
        ob["lean"]["binding"] = {
            "checker": "kernel",
            "kernel": {"source": self.KERNEL_SOURCE, "entry": ["DemoKernel.decide"],
                       "production": [{"file": SRC + "closed.rs", "contains": "demo_kernel::decide(a)"}]},
            "route_functions": binding["route_functions"],
            "statements": [dict(ref, binders={"a": {"role": "input", "meaning": "Any flag."}})],
            "trusted": {"compiler": "rustc runs the kernel as written."},
        }
        self.registry = registry
        return ob["lean"]["binding"]

    def kernel_problems(self) -> list[str]:
        self.copy.path(ci.KERNEL_REGISTRY).write_text(ci.json.dumps(self.registry), encoding="utf-8")
        return [p for p in self.problems() if "VP-02.O3" in p]

    def assertKernel(self, fragment: str) -> None:
        problems = self.kernel_problems()
        self.assertTrue(any(fragment in p for p in problems), f"{fragment!r} not in {problems}")

    def test_kernel_binding_is_accepted_and_counted(self) -> None:
        self.kernel_fixture()
        self.assertEqual(self.kernel_problems(), [])
        _, stats = self.copy.check()
        self.assertEqual(stats["exact_by_checker"].get("kernel"), 3)  # with VP-02.O1, O2

    def test_kernel_module_must_be_registered(self) -> None:
        self.kernel_fixture()
        self.registry["modules"] = []
        self.assertKernel("kernel binding without a registered kernel module")

    def test_kernel_module_must_be_generated(self) -> None:
        self.kernel_fixture()
        self.copy.path("experiments/sql-foundations/kernel/DemoKernel.lean").write_text(
            "def DemoKernel.decide (a : Bool) : Bool := a\n", encoding="utf-8")
        self.assertKernel("is not generated by --kernel")

    def test_kernel_module_must_be_transparent(self) -> None:
        self.kernel_fixture()
        self.copy.replace("experiments/sql-foundations/kernel/DemoKernel.lean", "\ndef ", "\npartial def ")
        self.assertKernel("has an opaque definition")

    def test_kernel_definition_must_exist(self) -> None:
        self.kernel_fixture()["kernel"]["entry"] = ["DemoKernel.other"]
        self.assertKernel("DemoKernel.other is not a generated definition")

    def test_kernel_theorem_must_be_challenged(self) -> None:
        self.kernel_fixture()
        self.registry["mutations"] = []
        self.assertKernel("no registered kernel mutation challenges decide_id")

    def test_kernel_theorem_must_be_about_the_kernel(self) -> None:
        self.kernel_fixture()
        self.copy.path("experiments/sql-foundations/kernel/DemoProofs.lean").write_text(
            "import DemoKernel\n\ntheorem decide_id (a : Bool) : a = a := rfl\n\n#print axioms decide_id\n",
            encoding="utf-8")
        self.assertKernel("decide_id states nothing about DemoKernel")

    def test_kernel_must_be_called_from_production(self) -> None:
        binding = self.kernel_fixture()
        binding["kernel"]["production"] = [{"file": SRC + "closed.rs", "contains": "fn kernel_demo("}]
        self.assertKernel("production call site does not call a cited kernel function")
        binding["kernel"]["production"] = [{"file": self.KERNEL_SOURCE, "contains": "decide(a"}]
        self.assertKernel("invalid production call site")

    def test_absent_obligation_fails_coverage(self) -> None:
        paths = {p["id"]: p for p in self.copy.inventory["paths"]}
        ob = paths["VP-08"]["obligations"][0]
        ob["lean"] = {"level": "absent"}
        self.assertDetected(f"VP-08/{ob['id']}: no Lean model (absent)")

    def test_inherited_obligations_drive_the_level(self) -> None:
        paths = {p["id"]: p for p in self.copy.inventory["paths"]}
        paths["VP-04"]["inherits_obligations_of"] = []
        for ob in paths["VP-04"]["obligations"]:
            ob["lean"] = {"level": "absent"}
        self.assertDetected("VP-04: lean_path_level partial disagrees with its obligations (absent)")

    def test_producer_must_belong_to_a_path(self) -> None:
        for p in self.copy.inventory["paths"]:
            if p["id"] == "VP-06":
                p["terminal_occurrences"] = ["OCC-EQ-SCRIPT"]
        self.assertDetected("OCC-EQ-IDENTICAL-STATEMENT: producer occurrence belongs to no path")

    # ---------------------------------------------------------------- route functions

    def test_new_route_stage_without_a_new_success_line_is_detected(self) -> None:
        """Like #127's FD rewrite: the proof input changes, no success line does."""
        self.copy.replace(
            SRC + "smt.rs",
            "    let proof = static_proof(pl, pr, opts.schema, &proof_opts);\n",
            "    let (pl, pr) = if opts.exact_arithmetic { (r, l) } else { (pl, pr) };\n"
            "    let proof = static_proof(pl, pr, opts.schema, &proof_opts);\n",
        )
        problems = self.problems()
        self.assertEqual(len(problems), 1, problems)
        self.assertIn("ROUTE CHANGED RF-WITHIN", problems[0])
        self.assertIn("VP-02, VP-03, VP-04", problems[0])

    def test_swapped_self_input_in_prove_with_parser_is_detected(self) -> None:
        """Reviewer's M1: prove_equivalent_smt[_extended] would compare the left query with itself."""
        self.copy.replace(
            SRC + "smt.rs",
            "prove_queries_with_keys(&l, &r, opts, &left.output_keys());",
            "prove_queries_with_keys(&l, &l, opts, &left.output_keys());",
        )
        self.assertOnlyRouteChanged("RF-PROVE-WITH-PARSER")

    def test_swapped_self_input_in_prove_queries_is_detected(self) -> None:
        """Reviewer's M2: the public smt::prove_queries would compare l with l."""
        self.copy.replace(
            SRC + "smt.rs",
            "    prove_queries_for_fallback(l, r, opts).0\n",
            "    prove_queries_for_fallback(l, l, opts).0\n",
        )
        self.assertOnlyRouteChanged("RF-PROVE-QUERIES")

    def test_sqlsolver_entry_bypassing_external_input_refusal_is_detected(self) -> None:
        """Reviewer's M3: calling run_sqlsolver directly skips the nondeterminism gate."""
        self.copy.replace(
            SRC + "sqlsolver.rs",
            "    prove_equivalent_with_backend(\n        left_sql,\n        right_sql,\n        Some(schema),\n"
            "        Backend::Sqlsolver,\n        timeout,\n        runner,\n        runtime,\n    )\n",
            "    run_sqlsolver(left_sql, right_sql, schema, runtime, timeout, runner)\n",
        )
        self.assertOnlyRouteChanged("RF-SQLSOLVER-ENTRY")

    def test_literal_change_in_a_route_function_is_detected(self) -> None:
        """Literal contents are part of the digest; only comments and whitespace are not."""
        self.copy.replace(SRC + "smt.rs", '"the queries are identical"', '"the queries match"')
        self.assertOnlyRouteChanged("RF-DYNAMIC-WITHIN")

    def test_dynamic_identity_cannot_bypass_deadline(self) -> None:
        self.copy.replace(
            SRC + "smt.rs", "dynamic_identity_within(l, r, opts)\n    };\n    settle_deadline(result, opts)",
            "dynamic_identity_within(l, r, opts)\n    };\n    result",
        )
        self.assertOnlyRouteChanged("RF-DYNAMIC")

    def test_disabled_volatile_gate_is_detected(self) -> None:
        """Reviewer's M6: the whole of volatile.rs is pinned."""
        self.copy.replace(
            SRC + "volatile.rs",
            "    pub fn hard_blocking(&self) -> Vec<String> {\n",
            "    pub fn hard_blocking(&self) -> Vec<String> {\n        return Vec::new();\n",
        )
        self.assertOnlyRouteChanged("RF-VOLATILE-FILE")

    def test_disabled_output_columns_gate_is_detected(self) -> None:
        """Reviewer's M7 (output_columns lives in canonical.rs)."""
        p = self.copy.path(SRC + "canonical.rs")
        t = p.read_text(encoding="utf-8")
        m = re.search(r"\npub\(crate\) fn output_columns\([^{]*\{\n", t)
        self.assertIsNotNone(m)
        p.write_text(t[:m.end()] + "    return None;\n" + t[m.end():], encoding="utf-8")
        self.assertDetected("ROUTE CHANGED RF-OUTPUT-COLUMNS")
        self.assertDetected("ROUTE CHANGED RF-CANONICAL-RULES-FILE")

    def test_widened_closed_whitelist_is_detected(self) -> None:
        """Reviewer's M13: the whole of closed.rs is pinned."""
        self.copy.replace(
            SRC + "closed.rs",
            "fn closed_expr(e: &Expr) -> bool {\n",
            "fn closed_expr(e: &Expr) -> bool {\n    if true { return true; }\n",
        )
        self.assertOnlyRouteChanged("RF-CLOSED-FILE")

    def test_success_through_a_variable_in_a_route_function_is_caught_by_its_digest(self) -> None:
        """No token sees a value carried by a variable; the pinned route function's digest does.

        This check complements the per-file rule helper pins.
        """
        self.copy.replace(
            SRC + "equivalence.rs",
            "    if allow_fallback {\n",
            "    let shortcut = smt.status;\n"
            "    if opts.extended_syntax {\n"
            "        out.status = if shortcut == SmtStatus::Unknown { out.status } else { out.status };\n"
            "    }\n"
            "    if allow_fallback {\n",
        )
        self.assertOnlyRouteChanged("RF-PROVE-PARSED")

    # ---------------------------------------------------------------- test scope

    def test_code_after_a_test_module_is_scanned(self) -> None:
        self.copy.append(SRC + "volatile.rs", "\nfn after() -> u8 { let _ = Proven; 0 }\n")
        self.assertDetected("UNCLASSIFIED T-SUCCESS occurrence at volatile.rs")

    def test_code_after_a_test_module_brace_on_the_same_line_refuses(self) -> None:
        self.copy.append(SRC + "volatile.rs", "\n#[cfg(test)]\nmod more {\n    fn x() {}\n} fn after() {}\n")
        with self.assertRaises(ci.InventoryError):
            self.copy.check()

    def test_producer_hidden_by_an_early_test_module_close_is_detected(self) -> None:
        """Reviewer's M8 and mut3: an indented `}` closes the test module early.

        Reopened as a second test module, the hidden producer is reported. Reopened as an
        indented plain module (mut3), the unbalanced indentation is refused (exit 2).
        """
        variants = {
            "second test module": ("#[cfg(test)]\nmod tests2 {\n", False),
            "indented plain module (mut3)": ("    mod rest {\n", True),
        }
        for name, (reopen, refused) in variants.items():
            with self.subTest(name):
                c = Copy()
                try:
                    c.replace(
                        SRC + "equivalence.rs",
                        "#[cfg(test)]\nmod tests {\n",
                        "#[cfg(test)]\nmod tests {\n    }\n"
                        "    pub fn hidden() -> EquivalenceStatus { EquivalenceStatus::Proven }\n" + reopen,
                    )
                    if refused:
                        with self.assertRaises(ci.InventoryError):
                            c.check()
                        continue
                    problems, _ = c.check()
                    self.assertTrue(
                        any(p.startswith("UNCLASSIFIED") and "pub fn hidden()" in p for p in problems), problems
                    )
                finally:
                    c.close()

    def test_test_only_file_also_compiled_through_path_is_scanned(self) -> None:
        """Reviewer's M9: a file reached by any non-test declaration is in scope."""
        self.copy.path(SRC + "shortcut.rs").write_text(
            "use crate::equivalence::EquivalenceStatus;\n"
            "pub fn guess() -> EquivalenceStatus {\n    EquivalenceStatus::Proven\n}\n",
            encoding="utf-8",
        )
        self.copy.append(
            SRC + "lib.rs", "\n#[cfg(test)]\nmod shortcut;\n#[path = \"shortcut.rs\"]\npub mod shortcut_real;\n"
        )
        self.assertDetected("UNCLASSIFIED T-SUCCESS occurrence at shortcut.rs")

    def test_raw_path_reopens_test_file(self) -> None:
        self.copy.append(SRC + 'plan/tests.rs', '\npub fn guess() -> SmtStatus { SmtStatus::Proven }\n')
        self.copy.append(SRC + 'lib.rs', '\n#[path = r"plan/tests.rs"]\npub mod other;\n')
        self.assertDetected('UNCLASSIFIED T-SUCCESS occurrence at plan/tests.rs')

    def test_hash_delimited_path_reopens_test_file(self) -> None:
        self.copy.append(SRC + 'plan/tests.rs', '\npub fn guess() -> SmtStatus { SmtStatus::Proven }\n')
        self.copy.append(SRC + 'lib.rs', '\n#[path = r##"plan/tests.rs"##]\npub mod other;\n')
        self.assertDetected('UNCLASSIFIED T-SUCCESS occurrence at plan/tests.rs')

    def test_mixed_item_breaks_cfg_continuity(self) -> None:
        self.copy.append(SRC + 'lib.rs', '\n#[cfg(test)]\n#[test] fn smoke() {} #[allow(dead_code)]\n'
                         'pub mod live {\n    pub fn guess() -> SmtStatus { SmtStatus::Proven }\n}\n')
        self.assertDetected('UNCLASSIFIED T-SUCCESS occurrence at lib.rs')

    def test_refuse_external_module(self) -> None:
        self.copy.path(SRC + '../other.rs').write_text('fn guess() { SmtStatus::Proven; }', encoding='utf-8')
        self.copy.append(SRC + 'lib.rs', '\n#[path = "../other.rs"]\npub mod other;\n')
        with self.assertRaisesRegex(ci.InventoryError, 'outside scanned files'):
            self.copy.check()

    def test_refuse_unscanned_extension(self) -> None:
        self.copy.path(SRC + 'other.inc').write_text('fn guess() { SmtStatus::Proven; }', encoding='utf-8')
        self.copy.append(SRC + 'lib.rs', '\n#[path = "other.inc"]\npub mod other;\n')
        with self.assertRaisesRegex(ci.InventoryError, 'outside scanned files'):
            self.copy.check()

    def test_refuse_stacked_path(self) -> None:
        self.copy.append(SRC + 'lib.rs', '\n#[allow(dead_code)] #[path = r##"plan/tests.rs"##]\npub mod other;\n')
        with self.assertRaisesRegex(ci.InventoryError, 'unsupported module path override'):
            self.copy.check()

    def test_refuse_escaped_path(self) -> None:
        self.copy.append(SRC + 'lib.rs', '\n#[path = "plan/\\x74ests.rs"]\npub mod other;\n')
        with self.assertRaisesRegex(ci.InventoryError, 'unsupported module path override'):
            self.copy.check()

    def test_refuse_ambiguous_path_target(self) -> None:
        self.copy.append(SRC + 'lib.rs', '\n#[path="plan/tests.rs"]\npub mod\n other;\n')
        with self.assertRaisesRegex(ci.InventoryError, 'unsupported module path override'):
            self.copy.check()

    def test_refuse_conditional_path(self) -> None:
        self.copy.append(SRC + 'lib.rs', '\n#[cfg_attr(all(), path="plan/tests.rs")]\npub mod other;\n')
        with self.assertRaisesRegex(ci.InventoryError, 'unsupported module path override'):
            self.copy.check()

    def test_refuse_mixed_path_target(self) -> None:
        self.copy.append(SRC + 'lib.rs', '\n#[path="plan/tests.rs"]\n#[allow(dead_code)] pub mod other;\n')
        with self.assertRaisesRegex(ci.InventoryError, 'unsupported module path override'):
            self.copy.check()

    def test_refuse_split_path_marker(self) -> None:
        self.copy.append(SRC + 'lib.rs', '\n#[\npath="plan/tests.rs"]\npub mod other;\n')
        with self.assertRaisesRegex(ci.InventoryError, 'unsupported module path override'):
            self.copy.check()

    def test_inline_test_item_consumes_cfg(self) -> None:
        self.copy.append(SRC + 'lib.rs', '\n#[cfg(test)]\n#[test] fn smoke() {}\npub mod live {\n'
                         '    pub fn guess() -> SmtStatus { SmtStatus::Proven }\n}\n')
        self.assertDetected('UNCLASSIFIED T-SUCCESS occurrence at lib.rs')

    def test_new_test_only_file_changes_the_recorded_scope(self) -> None:
        self.copy.path(SRC + "extra_tests.rs").write_text(
            "pub fn guess() -> u8 {\n    0\n}\n", encoding="utf-8"
        )
        self.copy.append(SRC + "lib.rs", "\n#[cfg(test)]\nmod extra_tests;\n")
        self.assertDetected("TEST SCOPE changed")

    def test_split_include_macro_refuses(self) -> None:
        self.copy.append(SRC + 'lib.rs', '\ninclude /* generated */\n    !("generated.inc");\n')
        with self.assertRaisesRegex(ci.InventoryError, 'include! is not followed'):
            self.copy.check()

    def test_split_include_in_comment_is_ignored(self) -> None:
        self.copy.append(SRC + 'lib.rs', '\n/* include\n    !("generated.inc"); */\n')
        self.assertEqual(self.copy.check()[0], [])

    def test_include_macro_refuses(self) -> None:
        self.copy.append(SRC + "lib.rs", '\ninclude!("generated.rs");\n')
        with self.assertRaises(ci.InventoryError):
            self.copy.check()

    def test_canonical_rule_change(self) -> None:
        marker = "    fn left_to_inner_by_foreign_key(&mut self, s: &mut Select) {"
        self.copy.replace(SRC + "canonical.rs", marker, marker + " if s.distinct { return; }")
        self.assertOnlyRouteChanged("RF-CANONICAL-RULES-FILE")

    def test_dynamic_identity_requires_original_text(self) -> None:
        self.copy.replace(SRC + "sqlx.rs", "&& left != right {", "&& false {")
        self.assertDetected("ROUTE CHANGED RF-SQLX")

    def test_fallback_respects_output_key(self) -> None:
        self.copy.replace(SRC + "smt.rs", "&& !relies_on_output", "&& true", count=2)
        self.assertOnlyRouteChanged("RF-WITH-KEYS")

    def test_script_routine_case(self) -> None:
        self.copy.replace(SRC + "equivalence.rs", "names.push(f.name.dotted());",
                          "names.push(f.upper_name());")
        self.assertOnlyRouteChanged("RF-ROUTINES")


if __name__ == "__main__":
    unittest.main(verbosity=2)
