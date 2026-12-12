import copy
import json
import os
from pathlib import Path
import subprocess
import unittest

from check_groups import MODULES
from replay_groups import audit, audit_names, claim, decode, generate, inputs, run_identity


class AuditTest(unittest.TestCase):
    def test_module_reports(self):
        self.assertEqual(sum(len(names.split()) for _, names in MODULES.values()), 14)
        for namespace, names in MODULES.values():
            expected = [f"{namespace}.{name}" for name in names.split()]
            lines = [f"'{name}' depends on axioms: [propext,\n Classical.choice,\n Quot.sound]" for name in expected]
            audit_names("\n".join(lines), expected)
            for index, line in enumerate(lines):
                for replacement in ([], [line, line], [line.replace(namespace, "Other")],
                                    [line.replace("Quot.sound", "sorryAx")]):
                    with self.assertRaises(ValueError):
                        audit_names("\n".join(lines[:index] + replacement + lines[index + 1:]), expected)

    def test_dependencies(self):
        lines = [f"'{name}' depends on axioms: [propext, Classical.choice, Quot.sound]"
                 for name in ("smoke_schema", "smoke_project", "corpus_schema", "corpus_project", "complete_batch")]
        valid = "\n".join(lines)
        audit(valid)
        for malformed in ("", "\n".join(lines[1:]), valid + "\n" + lines[0],
                          valid.replace("corpus_project", "other"),
                          valid.replace("propext", "propext, propext", 1),
                          valid.replace("propext", "sorryAx", 1),
                          valid.replace("Quot.sound", "unverified", 1)):
            with self.assertRaises(ValueError):
                audit(malformed)


class ReplayTest(unittest.TestCase):
    def verify_controls(self, lines, family, count):
        names = [f"{family}_{index}" for index in range(count)]
        source = lines[:2]
        for name, statement in zip(names, lines[2:], strict=True):
            self.assertTrue(statement.startswith("example :"))
            source.append(f"theorem {name}" + statement.removeprefix("example"))
            source.append(f"#print axioms {name}")
        result = subprocess.run(["lean", "-j1", "-DwarningAsError=true", "--stdin"],
                                input="\n".join(source), encoding="utf8", stdout=subprocess.PIPE,
                                check=True, timeout=90)
        audit_names(result.stdout, names)
        with self.assertRaises(ValueError):
            audit_names("\n".join(result.stdout.splitlines()[1:]), names)

    def setUp(self):
        path = Path(os.environ["KUMOSQL_GROUP_DISTINCT_REPORT"])
        self.report = decode(path.read_text(encoding="utf8"))
        generate(self.report)
        self.rows = self.report["recordings"]
        self.rows.sort(key=lambda row: (row["origin"] == "corpus", row["mode"] == "project"))

    def test_batch_in_lean(self):
        records = [f"Recording.mk {json.dumps(row['origin'] == 'smoke')} "
                   f"{json.dumps(row['mode'] == 'project')} {inputs(row)} "
                   f"{run_identity(row)} {claim(row['certificate'])}" for row in self.rows]
        lines = ["import GroupBinding", "open Prometheus.GroupRows",
                 f"example : BatchVerified [{', '.join(reversed(records))}] := (batch_iff _).mpr (by decide)"]
        for altered in [records[:-1], records + records[:1], records[:3] + records[2:3], []]:
            lines.append(f"example : ¬ BatchVerified [{', '.join(altered)}] := by rw [batch_iff]; decide")
        self.verify_controls(lines, "batch_control", 5)

    def test_report_shape(self):
        for value in (None, True, 476, "proven", self.rows):
            with self.assertRaisesRegex(ValueError, "report object"):
                generate(value)

    def test_consistent_wrong_column(self):
        lines = ["import GroupBinding", "open Prometheus.GroupRows"]
        for index, row in enumerate(self.rows):
            altered = copy.deepcopy(self.report)
            cert = altered["recordings"][index]["certificate"]
            wrong = 1 - row["certificate"]["group_column"]
            cert.update(group_column=wrong, before_column=wrong, after_column=wrong)
            with self.assertRaises(ValueError):
                generate(altered)
            smoke = json.dumps(row["origin"] == "smoke")
            lines.append(f"example : ¬ Verified {smoke} {claim(cert)} := by rw [verified_iff]; decide")
        self.verify_controls(lines, "wrong_column_control", 4)

    def test_wire_ordinals(self):
        raw = json.dumps(self.report)
        for field in ("before_column", "after_column", "group_column"):
            prefix = f'"{field}": '
            self.assertEqual(raw.count(prefix + "0"), 2)
            for token in ("-0", "-1", "0.0", "0e0", "NaN", "Infinity", "-Infinity"):
                with self.subTest(field=field, token=token), self.assertRaises(ValueError):
                    decode(raw.replace(prefix + "0", prefix + token, 1))

    def test_run_substitutions(self):
        inventory = self.report["inventory"]
        inventory.reverse()
        generate(self.report)
        proven = next(run for run in inventory if run[3] == "proven")
        other = next(run for run in inventory if run[3] == "unknown")
        proven[3], other[3] = other[3], proven[3]
        with self.assertRaises(ValueError):
            generate(self.report)
        proven[3], other[3] = other[3], proven[3]
        other[:3] = proven[:3]
        with self.assertRaises(ValueError):
            generate(self.report)

    def test_inventory(self):
        generate(self.report)
        for field in ("runs", "proven"):
            with self.assertRaises(ValueError):
                generate({**self.report, field: 0})
        for rows in (self.rows[1:], self.rows + self.rows, [self.rows[0]] * 4):
            with self.assertRaises(ValueError):
                generate(dict(self.report, recordings=rows))
        with self.assertRaises(ValueError):
            decode('{"mode":"sql","mode":"schema"}')
        for field in self.rows[0]:
            altered = copy.deepcopy(self.report)
            altered["recordings"][0][field] = None
            with self.assertRaises(ValueError):
                generate(altered)

    def test_fields(self):
        lines = ["import GroupBinding", "open Prometheus.GroupRows"]
        for index, row in enumerate(self.rows):
            for field, value in row["certificate"].items():
                altered = copy.deepcopy(self.report)
                cert = altered["recordings"][index]["certificate"]
                cert[field] = {bool: False, int: 99, str: "0" * 64}[type(value)]
                if field == "direction":
                    cert[field] = self.rows[index ^ 2]["certificate"][field]
                with self.assertRaises(ValueError):
                    generate(altered)
                smoke = json.dumps(index < 2)
                lines.append(f"example : ¬ Verified {smoke} {claim(cert)} := by rw [verified_iff]; decide")
        self.verify_controls(lines, "claim_control", 60)

    def test_run_identity_fields(self):
        lines = ["import GroupBinding", "open Prometheus.GroupRows"]
        for index, row in enumerate(self.rows):
            request = f"{json.dumps(index < 2)} {json.dumps(index % 2 == 1)}"
            for field in ("origin", "id", "mode", "status", "layout"):
                altered = copy.deepcopy(self.report)
                changed = altered["recordings"][index]
                partner = index ^ (2 if field in ("origin", "id") else 1)
                changed[field] = "unknown" if field == "status" else self.rows[partner][field]
                with self.assertRaises(ValueError):
                    generate(altered)
                args = f"{request} {run_identity(changed)} {claim(row['certificate'])}"
                lines.append(f"example : ¬ RunVerified {args} := by rw [run_iff]; decide")
        self.verify_controls(lines, "identity_control", 20)

    def test_inputs_with_unchanged_hashes(self):
        lines = ["import GroupBinding", "open Prometheus.GroupRows"]
        for index, row in enumerate(self.rows):
            request = f"{json.dumps(index < 2)} {json.dumps(index % 2 == 1)}"
            for field in ("before", "after", "type", "position", "views"):
                altered = copy.deepcopy(self.report)
                changed = altered["recordings"][index]
                columns = changed["layout"]["orders" if index < 2 else "shop.orders"]
                if field == "type":
                    columns[row["certificate"]["group_column"]][1] = "FLOAT64"
                elif field == "position":
                    columns.insert(0, ["other", "INT64"])
                elif field == "views":
                    changed["layout"] = self.rows[index ^ 1]["layout"]
                else:
                    changed[field] += " LIMIT 0"
                with self.assertRaises(ValueError):
                    generate(altered)
                args = f"{request} {inputs(changed)} {run_identity(row)} {claim(row['certificate'])}"
                lines.append(f"example : ¬ InputVerified {args} := by rw [input_iff]; decide")
        self.verify_controls(lines, "input_control", 20)

    def test_mode_binding(self):
        for schema, project in (self.rows[:2], self.rows[2:]):
            self.assertEqual(schema["certificate"], project["certificate"])
            self.assertNotEqual(schema["layout"], project["layout"])
            schema["mode"], project["mode"] = project["mode"], schema["mode"]
            with self.assertRaises(ValueError):
                generate(self.report)
            schema["mode"], project["mode"] = project["mode"], schema["mode"]
