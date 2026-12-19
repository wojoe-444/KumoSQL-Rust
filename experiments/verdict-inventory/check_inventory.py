"""Static drift check for the verdict-path inventory (#179).

Research tooling only. Standard library, offline, read-only. It reads the
prover's Rust source, the Lean experiment files and the rule audit, and checks
them against inventory.json. It never builds, runs or edits anything.

Usage (from the repository root or anywhere):

    python -B -I experiments/verdict-inventory/check_inventory.py
    python -B -I experiments/verdict-inventory/check_inventory.py --dump
    python -B -I experiments/verdict-inventory/check_inventory.py --root <repo copy>

Exit status 0 means no drift was detected, 1 means drift (each problem is
printed), and 2 means the inventory or the source could not be read.

What it checks:

* Every occurrence of a verdict-vocabulary token (inventory.json `scan.tokens`)
  in non-test prover source is classified by exactly one inventory entry, with
  the same count. A new, moved, reworded or duplicated occurrence is drift.
* Every classified occurrence still exists. A stale entry is drift.
* Every source, Lean and audit anchor named by a path, exclusion, trust-base
  item or helper still resolves.
* Every producer, mapping, composition and static-proof occurrence belongs to
  a path, and every excluded producer or mapping belongs to an exclusion.
* The code of every route function (an item, signature included, or a whole
  file `*`) still has its recorded SHA-256. Comments are removed, literal
  contents are kept and whitespace runs are collapsed. A change there can
  reroute a success without touching a success line (swapped inputs, a
  skipped gate), so it forces a re-read of the paths it serves.
* Explicitly excluded spellings (Decision::Holds) keep their pinned count.
* The set of files excluded as test-only is unchanged.
* Lean labels are consistent. A path's level is derived from all of its
  obligations, inherited ones included: `exact` only if every obligation is
  exact, `absent` only if none corresponds. `partial` needs a stated gap.
  Coverage gate: every obligation must name a Lean model, so `absent` fails.
  `exact` needs a structured source-projection binding (check_binding): a
  regenerated translation of the Rust decision, cited statements over it,
  and every theorem hypothesis bound as an input, a claim or a premise on a
  named trusted primitive. A binder whose type reads as a proposition cannot
  be an input, and the hypotheses of the conclusion (`A → B → C`) are bound
  in order, by their text. Prose bindings are refused.

Test scope: inline #[cfg(test)] modules are skipped to their matching brace;
a file is skipped only if every `mod` declaration reaching it (#[path]
honoured) is #[cfg(test)]. `include!` and code after a test module's closing
brace on the same line are refused (exit 2).

Limits: this is line-oriented matching after a small lexer removes comments
and literal contents. It is not parsing or dataflow. Success variants are
matched by bare name, so Self::, aliases, imports and line splits are seen,
but a success built by a macro, read from a constant, or carried by a value
from code outside the route functions is not. Helper pins cover the named
source items only. The repository inventory separately fingerprints complete
source files including kumosql-sql. Parser behavior, AST equality, printing
and SQLX masking remain in the semantic trust base.
Enclosing items come from rustfmt-style indentation, and a reflow that adds
or removes a trailing comma changes a digest (a false positive). Passing
says the inventory still matches the source text. It does not say any
obligation holds.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
from dataclasses import dataclass
from pathlib import Path

HERE = Path(__file__).resolve().parent
DEFAULT_ROOT = HERE.parent.parent
INVENTORY = HERE / "inventory.json"

ITEM_HEADER = re.compile(
    r"^(?P<indent>\s*)(?:pub(?:\([^)]*\))?\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?"
    r"(?P<kind>fn|enum|struct|impl|trait|mod)\b\s*(?:<[^>]*>\s*)?(?P<name>[A-Za-z_][A-Za-z0-9_]*)?"
)
TEST_ATTR = re.compile(r"^#\[cfg\(test\)\]\s*$")
PATH_ATTR = re.compile(r'^#\[\s*path\s*=\s*(?:r(?P<hashes>#*))?"(?P<path>[^"]*)"(?(hashes)(?P=hashes))\s*\]\s*$')
MOD_DECL_INLINE = re.compile(r"^(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*\{")
MOD_DECL_FILE = re.compile(r"^(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;\s*$")
INCLUDE_MACRO = re.compile(r"\binclude\s*!")


class InventoryError(Exception):
    """The inventory or the source tree could not be read."""


@dataclass(frozen=True)
class Occurrence:
    file: str
    item: str
    snippet: str
    token: str
    line: int
    following: str  # next non-blank source line, stripped (to tell identical lines apart)

    @property
    def key(self) -> tuple[str, str, str, str]:
        return (self.file, self.item, self.snippet, self.token)


def code_view(text: str, keep_literals: bool = False) -> list[tuple[str, bool]]:
    """Per line: the code with comments removed and string/char literal contents blanked
    (kept with `keep_literals`), and whether the line starts inside a string literal or
    block comment.

    A small Rust lexer: line and nested block comments, "..." and b"..." with escapes,
    r#"..."# raw strings, char literals versus lifetimes. Not a full tokenizer.
    """
    out: list[tuple[str, bool]] = []
    buf: list[str] = []
    state = "code"  # code | str | raw | block
    raw_hashes = 0
    depth = 0
    starts_inside = False
    i, n = 0, len(text)
    while i < n:
        c = text[i]
        if c == "\n":
            out.append(("".join(buf), starts_inside))
            buf = []
            starts_inside = state != "code"
            i += 1
            continue
        if state == "code":
            if text.startswith("//", i):
                while i < n and text[i] != "\n":
                    i += 1
                continue
            if text.startswith("/*", i):
                state, depth = "block", 1
                i += 2
                continue
            prev = text[i - 1] if i else " "
            m = re.match(r'b?r(#*)"', text[i:]) if c in "rb" and not (prev.isalnum() or prev == "_") else None
            if m:
                state, raw_hashes = "raw", len(m.group(1))
                buf.append(m.group(0) if keep_literals else '"')
                i += m.end()
                continue
            if c == '"':
                state = "str"
                buf.append('"')
                i += 1
                continue
            if c == "'":
                if text.startswith("\\", i + 1):
                    j = text.find("'", i + 2)
                    if j != -1:
                        buf.append(text[i:j + 1] if keep_literals else "' '")
                        i = j + 1
                        continue
                elif i + 2 < n and text[i + 2] == "'" and text[i + 1] != "\n":
                    buf.append(text[i:i + 3] if keep_literals else "' '")
                    i += 3
                    continue
            buf.append(c)
            i += 1
        elif state == "str":
            if c == "\\" and i + 1 < n and text[i + 1] != "\n":
                if keep_literals:
                    buf.append(text[i:i + 2])
                i += 2
                continue
            if c == '"':
                state = "code"
                buf.append('"')
            elif keep_literals:
                buf.append(c)
            i += 1
        elif state == "raw":
            if c == '"' and text.startswith("#" * raw_hashes, i + 1):
                state = "code"
                buf.append('"' + "#" * raw_hashes if keep_literals else '"')
                i += 1 + raw_hashes
                continue
            if keep_literals:
                buf.append(c)
            i += 1
        else:  # block comment
            if text.startswith("/*", i):
                depth += 1
                i += 2
            elif text.startswith("*/", i):
                depth -= 1
                i += 2
                if depth == 0:
                    state = "code"
            else:
                i += 1
    out.append(("".join(buf), starts_inside))
    return out


def rust_files(src: Path) -> list[Path]:
    if not src.is_dir():
        raise InventoryError(f"source directory not found: {src}")
    return sorted(p for p in src.rglob("*.rs") if p.is_file())


def module_files(path: Path, name: str, explicit: str | None) -> list[Path]:
    """Files a `mod name;` declaration in `path` can load (`#[path]` relative to its directory)."""
    if explicit is not None:
        return [(path.parent / explicit).resolve()]
    base = path.parent if path.name in ("mod.rs", "lib.rs", "main.rs") else path.with_suffix("")
    return [(base / f"{name}.rs").resolve(), (base / name / "mod.rs").resolve()]


def non_test_lines(
    path: Path, src: Path, decls: dict[Path, set[bool]], scanned: set[Path]
) -> list[tuple[int, str, str, str]]:
    """(number, original, code, code with literals) for lines outside inline #[cfg(test)] modules.

    An inline test module ends at the brace that matches its opening brace (counted on code
    with comments and literals removed), so code after it, at any indentation, is scanned.
    Every `mod name;` declaration is recorded in `decls` as test-only (True) or not (False),
    with its `#[path]` attribute if any. `include!` is refused: its target is not followed.
    """
    rel = path.relative_to(src).as_posix()
    text = path.read_text(encoding="utf-8")
    lines = text.splitlines()
    view = code_view(text)
    literal_view = code_view(text, keep_literals=True)
    masked = "\n".join(segment[0] for segment in view)
    include_lines = {masked.count("\n", 0, match.start()) for match in INCLUDE_MACRO.finditer(masked)}
    for marker in re.finditer(r"#\s*!?\s*\[\s*(?:cfg_attr|path)\b", masked):
        if marker[0].endswith("cfg_attr") or "\n" in marker[0] or "!" in marker[0]:
            raise InventoryError(f"{rel}: unsupported module path override or conditional attribute")
    out: list[tuple[int, str, str, str]] = []
    attrs: list[str] = []  # attribute lines (code) directly above the current line
    i = 0
    while i < len(lines):
        line, code = lines[i], view[i][0]  # literal contents and comments are already blank
        stripped = code.strip()
        if i in include_lines:
            raise InventoryError(f"{rel}:{i + 1}: include! is not followed; the scan cannot see its code")
        is_test = any(TEST_ATTR.match(a) for a in attrs)
        m_file = MOD_DECL_FILE.match(stripped)
        explicit = next((match['path'] for attr in attrs if (match := PATH_ATTR.match(attr))), None)
        if m_file:
            for target in module_files(path, m_file.group(1), explicit):
                if explicit is not None and target not in scanned:
                    raise InventoryError(f"{rel}:{i + 1}: module path override outside scanned files")
                decls.setdefault(target, set()).add(is_test)
        if is_test and MOD_DECL_INLINE.match(stripped):
            depth, end = 0, None
            for j in range(i, len(lines)):
                segment = view[j][0]
                for k, ch in enumerate(segment):
                    if ch == "{":
                        depth += 1
                    elif ch == "}":
                        depth -= 1
                        if depth == 0:
                            if segment[k + 1:].strip():
                                raise InventoryError(
                                    f"{rel}:{j + 1}: code after the closing brace of a test module "
                                    "on the same line; the test-module filter cannot be trusted here"
                                )
                            end = j
                            break
                if end is not None:
                    break
            if end is None:
                raise InventoryError(f"{rel}:{i + 1}: unterminated #[cfg(test)] module")
            attrs = []
            i = end + 1
            continue
        single_attr = stripped.startswith("#[") and stripped.endswith("]") and stripped.count("]") == 1
        if re.search(r"#\s*\[\s*path\b", stripped):
            override = PATH_ATTR.fullmatch(literal_view[i][0].strip())
            if not single_attr or not override or (
                override['hashes'] is None and '\\' in override['path']
            ) or any(PATH_ATTR.match(attr) for attr in attrs):
                raise InventoryError(f"{rel}:{i + 1}: unsupported module path override")
        if single_attr:
            attrs.append(literal_view[i][0].strip())  # keeps the quoted #[path] target
        elif stripped:
            if explicit is not None and not m_file:
                raise InventoryError(f"{rel}:{i + 1}: unsupported module path override target")
            attrs = []
        out.append((i + 1, line, code, literal_view[i][0]))
        i += 1
    return out


@dataclass
class Scan:
    occurrences: list[Occurrence]
    bodies: dict[tuple[str, str], list[str]]  # (file, item or "*") -> code lines with literals
    excluded_spellings: dict[str, int]  # spelling id -> occurrences removed before matching
    files: list[str]  # scanned files, relative to the source root
    test_only_files: list[str]  # files every `mod` declaration of which is #[cfg(test)]


def scan(src: Path, scan_config: dict) -> Scan:
    """Token occurrences, item bodies and excluded spellings for the non-test source."""
    compiled = [(t["id"], re.compile(t["regex"]), t.get("item_kind")) for t in scan_config["tokens"]]
    spellings = [(s["id"], re.compile(s["regex"])) for s in scan_config.get("excluded_spellings", [])]
    decls: dict[Path, set[bool]] = {}
    per_file: dict[Path, list[tuple[int, str, str, str]]] = {}
    files = rust_files(src)
    scanned = {path.resolve() for path in files}
    for path in files:
        per_file[path] = non_test_lines(path, src, decls, scanned)
    # A file is out of scope only if it is declared, and every declaration is test-only.
    test_only = {p for p, kinds in decls.items() if kinds == {True}}
    result = Scan([], {}, {s_id: 0 for s_id, _ in spellings}, [], [])
    for path in files:
        rel = path.relative_to(src).as_posix()
        if path.resolve() in test_only:
            result.test_only_files.append(rel)
            continue
        result.files.append(rel)
        stack: list[tuple[str, str, str]] = []  # (indent, kind, name)
        pending: tuple[str, str, str] | None = None
        signature: list[str] = []
        rows = per_file[path]
        for index, (number, raw, line, literal) in enumerate(rows):
            if stack and line.rstrip() == stack[-1][0] + "}":
                stack.pop()
            header = ITEM_HEADER.match(line)
            text = raw.strip()
            if literal.strip():
                result.bodies.setdefault((rel, "*"), []).append(literal)
                for depth in range(1, len(stack) + 1):
                    key = (rel, "::".join(f"{k} {n}" for _, k, n in stack[:depth]))
                    result.bodies.setdefault(key, []).append(literal)
            if line.strip():
                matched = line
                for s_id, regex in spellings:
                    matched, hits = regex.subn(" ", matched)
                    result.excluded_spellings[s_id] += hits
                following = next((r.strip() for _, r, _, _ in rows[index + 1:] if r.strip()), "")
                for token_id, regex, kind in compiled:
                    if kind is not None and (not stack or stack[-1][1] != kind):
                        continue
                    if regex.search(matched):
                        item = "::".join(f"{k} {n}" for _, k, n in stack) or "<top>"
                        result.occurrences.append(Occurrence(rel, item, text, token_id, number, following))
            end = line.rstrip()
            if header and header.group("name"):
                pending = (header.group("indent"), header.group("kind"), header.group("name"))
                signature = []
            if pending is not None:
                if literal.strip():
                    signature.append(literal)
                # A signature may span lines: it opens a body at `{` or declares at `;`.
                if end.endswith("{"):
                    stack.append(pending)
                    key = (rel, "::".join(f"{k} {n}" for _, k, n in stack))
                    result.bodies.setdefault(key, []).extend(signature)
                    pending = None
                elif end.endswith(";") or end.endswith("}"):
                    pending = None
        if stack:
            raise InventoryError(
                f"{rel}: unclosed item(s) {[k + ' ' + n for _, k, n in stack]} at end of file; "
                "enclosing-item attribution cannot be trusted here"
            )
    return result


def digest(lines: list[str]) -> str:
    """SHA-256 of code with comments removed and all whitespace runs collapsed to one space.

    Literal contents are kept, so `"EQ"` becoming `"NEQ"` changes the digest; a reflow over
    lines does not. Whitespace inside string literals is collapsed too.
    """
    return hashlib.sha256(" ".join(" ".join(lines).split()).encode("utf-8")).hexdigest()


def route_digests(src: Path, scan_config: dict) -> dict[tuple[str, str], str]:
    """Digest of every item's code (with its signature) and of every file's code ("*")."""
    return {k: digest(v) for k, v in scan(src, scan_config).bodies.items()}


def load(path: Path) -> dict:
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as e:
        raise InventoryError(f"cannot read inventory {path}: {e}") from e


def anchor_found(root: Path, anchor: dict) -> bool:
    path = root / anchor["file"]
    return path.is_file() and anchor["contains"] in path.read_text(encoding="utf-8")


def classify(occurrences: list[Occurrence], entries: list[dict]) -> tuple[dict, list[str]]:
    """Map each occurrence to one inventory entry. Returns entry id -> occurrences, problems."""
    problems: list[str] = []
    by_key: dict[tuple, list[dict]] = {}
    for e in entries:
        by_key.setdefault((e["file"], e["item"], e["snippet"], e["token"]), []).append(e)
    hits: dict[str, list[Occurrence]] = {e["id"]: [] for e in entries}
    for occ in occurrences:
        candidates = by_key.get(occ.key, [])
        if len(candidates) > 1:
            candidates = [e for e in candidates if e.get("follows") == occ.following]
        where = f"{occ.file}:{occ.line} in {occ.item}"
        if not candidates:
            problems.append(f"UNCLASSIFIED {occ.token} occurrence at {where}: {occ.snippet}")
        elif len(candidates) > 1:
            ids = ", ".join(e["id"] for e in candidates)
            problems.append(f"AMBIGUOUS occurrence at {where} matches {ids}; add a `follows` discriminator")
        else:
            entry = candidates[0]
            if "follows" in entry and entry["follows"] != occ.following:
                problems.append(
                    f"UNCLASSIFIED {occ.token} occurrence at {where}: {occ.snippet} "
                    f"(the next line is no longer {entry['follows']!r} as {entry['id']} expects)"
                )
                continue
            hits[entry["id"]].append(occ)
    for e in entries:
        found = hits[e["id"]]
        expected = e.get("count", 1)
        if not found:
            problems.append(f"STALE {e['id']}: no longer found in {e['file']} {e['item']}: {e['snippet']}")
        elif len(found) != expected:
            where = ", ".join(f"{o.file}:{o.line}" for o in found)
            problems.append(f"{e['id']}: expected {expected} occurrence(s), found {len(found)} at {where}")
    return hits, problems


def lean_result_exists(lean_dir: Path, ref: dict) -> bool:
    path = lean_dir / ref["file"]
    if not path.is_file():
        return False
    body = path.read_text(encoding="utf-8")
    return re.search(rf"^(?:theorem|lemma)\s+{re.escape(ref['name'])}\b", body, re.M) is not None


OPEN = {"(": ")", "[": "]", "{": "}", "\u2983": "\u2984"}
BINDER_ROLES = {"input", "claim", "premise"}
BINDING_CHECKER = "source-projection"


def lean_signature(body: str, name: str) -> tuple[list[tuple[str, list[str], str]], str] | None:
    """Binder groups and conclusion of `theorem name`, or None for syntax this reader refuses.

    Each group is (bracket, names, type). The conclusion runs to the first top-level `:=`.
    """
    m = re.search(rf"^theorem\s+{re.escape(name)}(?=\s)", body, re.M)
    if not m:
        return None
    i, groups = m.end(), []
    while True:
        while i < len(body) and body[i].isspace():
            i += 1
        if i >= len(body):
            return None
        c = body[i]
        if c in OPEN:
            depth, j = 0, i
            while j < len(body):
                if body[j] in OPEN:
                    depth += 1
                elif body[j] in OPEN.values():
                    depth -= 1
                    if depth == 0:
                        break
                j += 1
            inner, top, depth = body[i + 1:j], None, 0
            for k, ch in enumerate(inner):
                depth += (ch in OPEN) - (ch in OPEN.values())
                if ch == ":" and depth == 0 and inner[k + 1:k + 2] != "=":
                    top = k
                    break
            if top is None:
                return None  # anonymous instance or unsupported binder
            names = inner[:top].split()
            if not names or not all(re.fullmatch(r"[A-Za-z_][\w']*", n) for n in names):
                return None
            groups.append((c, names, inner[top + 1:]))
            i = j + 1
        elif c == ":" and body[i + 1:i + 2] != "=":
            depth, j = 0, i + 1
            while j < len(body):
                ch = body[j]
                depth += (ch in OPEN) - (ch in OPEN.values())
                if ch == ":" and body[j + 1:j + 2] == "=" and depth == 0:
                    return groups, body[i + 1:j]
                j += 1
            return None
        else:
            return None


# A binder type that states something (a relation, a connective or a quantifier) is a
# hypothesis: it may restrict the claim or rest on a primitive, but it is never an input.
PROPOSITION = re.compile(r"[=\u2260\u2264\u2265<>\u2208\u2209\u2200\u2203\u2227\u2228\u00ac\u2194]|\b(?:True|False)\b")


def conclusion_hypotheses(conclusion: str) -> list[str] | None:
    """The hypotheses `A`, `B` of a conclusion `A → B → C`, whitespace collapsed.

    Arrows count at bracket depth zero until a part opens with a quantifier, which scopes
    over the rest. None when an iff at depth zero meets such an arrow (precedence this
    reader does not resolve).
    """
    parts, depth, start, i = [], 0, 0, 0
    text = conclusion
    iff = False
    while i < len(text):
        ch = text[i]
        if ch in OPEN:
            depth += 1
        elif ch in OPEN.values():
            depth -= 1
        elif depth == 0 and ch == "\u2194":
            iff = True
        elif depth == 0 and (ch == "\u2192" or text.startswith("->", i)):
            part = " ".join(text[start:i].split())
            if part.startswith(("\u2200", "\u2203", "fun ", "\u03bb")):
                break
            parts.append(part)
            i += 1 if ch == "\u2192" else 2
            start = i
            continue
        i += 1
    if iff and parts:
        return None
    return parts


def check_binding(root: Path, lean_dir: Path, inventory: dict, pid: str, ob: dict) -> list[str]:
    """The source-projection correspondence checker for an `exact` obligation.

    It accepts only a structured binding. The Lean statements must be cited results
    that import the translator's projection, state a conclusion about its definitions,
    print their axioms, and bind every hypothesis: an input ranges over all values the
    Rust state can take, a claim restricts what is asserted, and a premise names a
    trusted primitive. The projection must be registered with check_admission.py,
    which regenerates it from the current Rust. Route functions must be pinned for the path.
    """
    where = f"{pid}/{ob['id']}"
    binding = ob["lean"].get("binding")
    if not isinstance(binding, dict) or binding.get("checker") not in {BINDING_CHECKER, KERNEL_CHECKER}:
        return [f"{where}: no implementation correspondence checker registered for this binding"]
    problems: list[str] = []
    trusted = binding.get("trusted")
    if not isinstance(trusted, dict) or not trusted or not all(
            isinstance(v, str) and v.strip() for v in trusted.values()):
        problems.append(f"{where}: binding names no trusted base")
        trusted = {}
    if binding["checker"] == KERNEL_CHECKER:
        lean_file, defs, mutated, kernel_problems = kernel_projection(root, where, binding)
        problems += kernel_problems
    else:
        lean_file, mutated = source_projection(root, lean_dir, where, binding, problems), None
        defs = set(re.findall(r"^def\s+(\w+)", lean_file.read_text(encoding="utf-8"), re.M)) \
            if lean_file.is_file() else set()
    problems += bound_statements(root, lean_dir, inventory, pid, ob, binding, trusted,
                                 lean_file, defs, mutated)
    return problems


KERNEL_CHECKER = "kernel"
KERNEL_REGISTRY = "experiments/proof-coverage/kernel_mutations.json"
KERNEL_HEADER = "/- Generated with --kernel {}. Do not edit: change the Rust and regenerate. -/"
# Lean features that let a generated definition escape the theorems about it.
KERNEL_ESCAPES = re.compile(r"\b(partial|unsafe|opaque|implemented_by|extern|sorry|axiom)\b")


def kernel_projection(root: Path, where: str, binding: dict):
    """Tier 3 (PLAN.md): Lean generated by the general `--kernel` translator.

    check_kernel.py (run by check_lean.py) regenerates every registered module byte for byte
    and runs each registered source mutation, which must make its named theorem fail. Here
    the binding must name a registered module, transparent definitions in it and production
    call sites outside the kernel that call one of them.
    """
    problems: list[str] = []
    kernel = binding.get("kernel")
    registry = root / KERNEL_REGISTRY
    missing = (Path(), set(), set(), [f"{where}: kernel binding without a registered kernel module"])
    if not isinstance(kernel, dict) or set(kernel) != {"source", "entry", "production"} \
            or not registry.is_file():
        return missing
    reg = json.loads(registry.read_text(encoding="utf-8"))
    outputs = {m["source"]: m["output"] for m in reg.get("modules", [])}
    source = kernel["source"]
    if source not in outputs:
        return missing
    lean_file = root / outputs[source]
    text = lean_file.read_text(encoding="utf-8") if lean_file.is_file() else ""
    if not text.startswith(KERNEL_HEADER.format(source)):
        problems.append(f"{where}: {outputs[source]} is not generated by --kernel")
    if KERNEL_ESCAPES.search(text):
        problems.append(f"{where}: {outputs[source]} has an opaque definition")
    generated = set(re.findall(r"^def\s+(\S+)", text, re.M))
    entry = kernel["entry"]
    if not isinstance(entry, list) or not entry:
        problems.append(f"{where}: kernel binding names no definition")
        entry = []
    for name in entry:
        if name not in generated:
            problems.append(f"{where}: {name} is not a generated definition")
    defs = {n for name in generated for n in (name, name.rpartition(".")[2])}
    production = kernel["production"]
    if not isinstance(production, list) or not production:
        problems.append(f"{where}: kernel binding has no production call site")
        production = []
    for site in production:
        if not isinstance(site, dict) or site.get("file") == source or not anchor_found(root, site):
            problems.append(f"{where}: invalid production call site {site}")
        elif not any(re.search(rf"\b{re.escape(n.rpartition('.')[2])}\s*\(", site["contains"]) for n in entry):
            problems.append(f"{where}: production call site does not call a cited kernel function")
    mutated = {m.get("theorem") for m in reg.get("mutations", []) if m.get("source") == source}
    return lean_file, defs, mutated, problems


def source_projection(root: Path, lean_dir: Path, where: str, binding: dict, problems: list[str]) -> Path:
    """Tier 2: a shape-matching translator registered with check_admission.py."""
    projection = binding.get("projection", {})
    lean_file = lean_dir / projection.get("lean", "")
    registered = projection.get("registered", {})
    command = projection.get("command", "")
    if not lean_file.is_file() or f"Generated with {command}" not in lean_file.read_text(encoding="utf-8"):
        problems.append(f"{where}: projection {projection.get('lean')} is not generated by {command!r}")
    var = re.fullmatch(rf'(\w+): "{re.escape(command)}"', registered.get("contains", ""))
    runner = root / registered.get("file", "")
    if not (var and command and anchor_found(root, registered) and re.search(
            rf'^{var[1]} = BEHAVIOR / "{re.escape(lean_file.name)}"$',
            runner.read_text(encoding="utf-8"), re.M)):
        problems.append(f"{where}: projection {lean_file.name} is not regenerated by check_admission.py")
    return lean_file


def bound_statements(root: Path, lean_dir: Path, inventory: dict, pid: str, ob: dict, binding: dict,
                     trusted: dict, lean_file: Path, defs: set[str], mutated: set | None) -> list[str]:
    """Anchors, pinned route functions and the binders of every cited Lean statement.

    `mutated` is the set of theorems a registered kernel mutation challenges, or None for a
    source projection (check_admission.py runs those mutations by module).
    """
    where = f"{pid}/{ob['id']}"
    problems: list[str] = []
    for anchor in binding.get("rust", []):
        if not anchor_found(root, anchor):
            problems.append(f"{where}: binding anchor not found in {anchor['file']}: {anchor['contains']}")
    routes = {rf["id"]: rf for rf in inventory["route_functions"]}
    if not binding.get("route_functions"):
        problems.append(f"{where}: binding pins no route function")
    for rid in binding.get("route_functions", []):
        if pid not in routes.get(rid, {}).get("paths", []):
            problems.append(f"{where}: route function {rid} is not pinned for {pid}")
    cited = {(r["file"], r["name"]) for r in ob["lean"].get("refs", [])}
    statements = binding.get("statements", [])
    if not statements:
        problems.append(f"{where}: binding states no Lean statement")
    for st in statements:
        name = st.get("name", "")
        if (st.get("file"), name) not in cited:
            problems.append(f"{where}: statement {name} is not a cited Lean result")
            continue
        path = lean_dir / st["file"]
        body = path.read_text(encoding="utf-8") if path.is_file() else ""
        if not re.search(rf"^import {re.escape(lean_file.stem)}$", body, re.M):
            problems.append(f"{where}: {path.name} does not import {lean_file.stem}")
        if not re.search(rf"^#print axioms {re.escape(name)}$", body, re.M):
            problems.append(f"{where}: {name} does not print its axioms")
        if mutated is not None and name not in mutated:
            problems.append(f"{where}: no registered kernel mutation challenges {name}")
        signature = lean_signature(body, name)
        if signature is None:
            problems.append(f"{where}: cannot read the binders of {name}")
            continue
        groups, conclusion = signature
        if not defs & set(re.findall(r"\w+", conclusion)):
            problems.append(f"{where}: {name} states nothing about {lean_file.stem}")
        names = [n for _, ns, _ in groups for n in ns]
        types = {n: ty for _, ns, ty in groups for n in ns}
        binders = st.get("binders", {})
        if len(set(names)) != len(names):
            problems.append(f"{where}: {name} repeats a binder name")
        for n in names:
            b = binders.get(n)
            if not isinstance(b, dict) or b.get("role") not in BINDER_ROLES or not str(b.get("meaning", "")).strip():
                problems.append(f"{where}: binder {n} of {name} is not bound to the Rust decision")
            elif b["role"] == "premise" and b.get("trust") not in trusted:
                problems.append(f"{where}: premise {n} of {name} names no trusted primitive")
            elif b["role"] == "input" and PROPOSITION.search(types[n]):
                problems.append(f"{where}: binder {n} of {name} is a hypothesis, not an input")
        for n in sorted(set(binders) - set(names)):
            problems.append(f"{where}: {name} has no binder {n}")
        hypotheses = conclusion_hypotheses(conclusion)
        bound = st.get("hypotheses", [])
        if hypotheses is None:
            problems.append(f"{where}: cannot read the hypotheses of the conclusion of {name}")
        elif [h.get("text") for h in bound] != hypotheses:
            problems.append(f"{where}: the conclusion of {name} has hypotheses {hypotheses}, "
                            f"bound: {[h.get('text') for h in bound]}")
        for h in bound:
            if h.get("role") not in {"claim", "premise"} or not str(h.get("meaning", "")).strip():
                problems.append(f"{where}: hypothesis {h.get('text')!r} of {name} is not bound "
                                "to the Rust decision")
            elif h["role"] == "premise" and h.get("trust") not in trusted:
                problems.append(f"{where}: hypothesis {h.get('text')!r} of {name} names no "
                                "trusted primitive")
    return problems


def obligations_of(path: dict, paths: dict[str, dict], seen: tuple = ()) -> list[dict]:
    """A path's own obligations plus those it inherits (transitively)."""
    if path["id"] in seen:
        raise InventoryError(f"inheritance cycle through {path['id']}")
    out = list(path["obligations"])
    for parent in path.get("inherits_obligations_of", []):
        if parent not in paths:
            raise InventoryError(f"{path['id']} inherits from unknown path {parent}")
        out.extend(obligations_of(paths[parent], paths, seen + (path["id"],)))
    return out


def check(root: Path, inventory: dict) -> tuple[list[str], dict]:
    src = root / inventory["scan"]["source_root"]
    scanned = scan(src, inventory["scan"])
    occurrences = scanned.occurrences
    entries = inventory["occurrences"]
    problems: list[str] = []

    ids = [e["id"] for e in entries]
    for dup in sorted({i for i in ids if ids.count(i) > 1}):
        problems.append(f"duplicate occurrence id {dup}")
    hits, classification_problems = classify(occurrences, entries)
    problems += classification_problems

    roles = inventory["roles"]
    by_id = {e["id"]: e for e in entries}
    for e in entries:
        if e["role"] not in roles:
            problems.append(f"{e['id']}: unknown role {e['role']}")

    lean_levels = inventory["lean_correspondence_levels"]
    lean_dir = root / inventory["lean"]["directory"]
    audit_file = root / inventory["audit"]["file"]
    audit = audit_file.read_text(encoding="utf-8") if audit_file.is_file() else ""
    if not audit:
        problems.append(f"audit file missing: {inventory['audit']['file']}")

    def audit_ok(ref: str) -> bool:
        return bool(re.search(rf"^\| {re.escape(ref)}(?: \(corrected\))? \|", audit, re.M))

    paths = {p["id"]: p for p in inventory["paths"]}
    if len(paths) != len(inventory["paths"]):
        problems.append("duplicate path id")
    obligation_ids = [ob["id"] for p in inventory["paths"] for ob in p["obligations"]]
    for dup in sorted({i for i in obligation_ids if obligation_ids.count(i) > 1}):
        problems.append(f"duplicate obligation id {dup}")

    claimed_by_path: set[str] = set()
    claimed_by_exclusion: set[str] = set()
    path_levels: dict[str, str] = {}
    for pid, p in paths.items():
        terminals = p.get("terminal_occurrences", [])
        if not terminals:
            problems.append(f"{pid}: names no terminal occurrence")
        for oid in terminals:
            role = by_id.get(oid, {}).get("role")
            if role not in roles or not roles[role].get("terminal"):
                problems.append(f"{pid}: terminal {oid} is not a terminal-capable occurrence ({role})")
        for oid in terminals + p.get("route_occurrences", []):
            if oid not in by_id:
                problems.append(f"{pid}: unknown occurrence {oid}")
            claimed_by_path.add(oid)
        for other in p.get("composes", []):
            if other not in paths:
                problems.append(f"{pid}: composes unknown path {other}")
        for anchor in p.get("source_anchors", []):
            if not anchor_found(root, anchor):
                problems.append(f"{pid}: anchor not found in {anchor['file']}: {anchor['contains']}")
        for ref in p.get("audit_refs", []):
            if audit and not audit_ok(ref):
                problems.append(f"{pid}: audit row {ref} not found")
        for ob in p["obligations"]:
            where = f"{pid}/{ob['id']}"
            lean = ob["lean"]
            level = lean["level"]
            if level not in lean_levels:
                problems.append(f"{where}: unknown Lean level {level}")
            if level == "absent":
                problems.append(f"{where}: no Lean model (absent); coverage requires a checked model theorem")
            if level == "exact" and not lean.get("binding"):
                problems.append(f"{where}: exact correspondence needs a recorded binding to the Rust check")
            if level == "exact" and lean.get("binding"):
                problems += check_binding(root, lean_dir, inventory, pid, ob)
            if level != "absent" and not lean.get("refs"):
                problems.append(f"{where}: {level} correspondence names no Lean result")
            if level != "absent" and not lean.get("gap") and level != "exact":
                problems.append(f"{where}: partial correspondence must state its gap")
            for ref in lean.get("refs", []):
                if not lean_result_exists(lean_dir, ref):
                    problems.append(f"{where}: Lean result {ref['file']}:{ref['name']} not found")
            for anchor in ob.get("source_anchors", []):
                if not anchor_found(root, anchor):
                    problems.append(f"{where}: anchor not found in {anchor['file']}: {anchor['contains']}")
            for ref in ob.get("audit_refs", []):
                if audit and not audit_ok(ref):
                    problems.append(f"{where}: audit row {ref} not found")
        try:
            all_obligations = obligations_of(p, paths)
        except InventoryError as e:
            problems.append(str(e))
            all_obligations = p["obligations"]
        level = derive_path_level([ob["lean"]["level"] for ob in all_obligations])
        path_levels[pid] = level
        if p["lean_path_level"] != level:
            problems.append(f"{pid}: lean_path_level {p['lean_path_level']} disagrees with its obligations ({level})")

    for x in inventory["exclusions"]:
        for oid in x.get("occurrences", []):
            if oid not in by_id:
                problems.append(f"{x['id']}: unknown occurrence {oid}")
            claimed_by_exclusion.add(oid)
        for anchor in x.get("source_anchors", []):
            if not anchor_found(root, anchor):
                problems.append(f"{x['id']}: anchor not found in {anchor['file']}: {anchor['contains']}")
        for ref in x.get("lean_refs", []):
            if not lean_result_exists(lean_dir, ref):
                problems.append(f"{x['id']}: Lean result {ref['file']}:{ref['name']} not found")

    route_by_id = {rf["id"]: rf for rf in inventory["route_functions"]}
    # Trust base and helpers: neither is digested unless pinned, but their anchors and
    # path references must stay valid, and a pinned helper must name a real route function.
    for section in ("trust_base", "helpers"):
        for item in inventory.get(section, {}).get("items", []):
            for pid in item.get("paths", []):
                if pid not in paths:
                    problems.append(f"{item['id']}: unknown path {pid}")
            for anchor in item.get("source_anchors", []):
                if not anchor_found(root, anchor):
                    problems.append(f"{item['id']}: anchor not found in {anchor['file']}: {anchor['contains']}")
            pinned = item.get("pinned")
            if section == "helpers" and pinned is not None:
                rf = route_by_id.get(pinned)
                if rf is None:
                    problems.append(f"{item['id']}: pinned by unknown route function {pinned}")
                elif rf["file"] != item["file"]:
                    problems.append(f"{item['id']}: pinned route function {pinned} is in {rf['file']}")
            if section == "helpers" and pinned is None and not item.get("source_anchors"):
                problems.append(f"{item['id']}: an unpinned helper needs a call-site anchor")

    digests = {k: digest(v) for k, v in scanned.bodies.items()}
    route_ids = set()
    for rf in inventory["route_functions"]:
        if rf["id"] in route_ids:
            problems.append(f"duplicate route id {rf['id']}")
        route_ids.add(rf["id"])
        actual_digest = digests.get((rf["file"], rf["item"]))
        if actual_digest is None:
            problems.append(f"STALE route function {rf['id']}: {rf['file']} {rf['item']} not found")
        elif actual_digest != rf["sha256"]:
            problems.append(
                f"ROUTE CHANGED {rf['id']} ({rf['file']} {rf['item']}): re-read paths "
                f"{', '.join(rf['paths'])} and update the digest to {actual_digest}"
            )
        for pid in rf["paths"]:
            if pid not in paths:
                problems.append(f"{rf['id']}: unknown path {pid}")
    for pid, p in paths.items():
        if not any(pid in rf["paths"] for rf in inventory["route_functions"]):
            problems.append(f"{pid}: no route function pins this path")

    # Explicitly excluded spellings are removed before matching, but their count is pinned.
    for spelling in inventory["scan"].get("excluded_spellings", []):
        found = scanned.excluded_spellings.get(spelling["id"], 0)
        if found != spelling["expected_count"]:
            problems.append(
                f"EXCLUDED SPELLING {spelling['id']}: expected {spelling['expected_count']} occurrence(s), "
                f"found {found}; review the new uses ({spelling['reason']})"
            )
    expected_test_only = sorted(inventory["scan"].get("test_only_files", []))
    if sorted(scanned.test_only_files) != expected_test_only:
        problems.append(
            f"TEST SCOPE changed: files excluded as test-only are {sorted(scanned.test_only_files)}, "
            f"inventory expects {expected_test_only}"
        )

    for e in entries:
        rule = roles.get(e["role"], {}).get("must_be_claimed_by")
        if rule == "path" and e["id"] not in claimed_by_path:
            problems.append(f"{e['id']}: {e['role']} occurrence belongs to no path")
        if rule == "exclusion" and e["id"] not in claimed_by_exclusion:
            problems.append(f"{e['id']}: {e['role']} occurrence belongs to no exclusion")
        if rule == "any" and e["id"] not in claimed_by_path | claimed_by_exclusion:
            problems.append(f"{e['id']}: {e['role']} occurrence belongs to no path or exclusion")

    for item in inventory["lean"].get("results_without_production_path", []):
        for ref in item["refs"]:
            if not lean_result_exists(lean_dir, ref):
                problems.append(f"Lean result {ref['file']}:{ref['name']} (unmatched list) not found")

    role_counts: dict[str, int] = {}
    for oid, found in hits.items():
        role = by_id[oid]["role"]
        role_counts[role] = role_counts.get(role, 0) + len(found)
    unclassified = sum(1 for msg in classification_problems if msg.startswith(("UNCLASSIFIED", "AMBIGUOUS")))
    if unclassified:
        role_counts["UNCLASSIFIED"] = unclassified
    stats = {
        "source_root": inventory["scan"]["source_root"],
        "source_files_scanned": len(scanned.files),
        "test_only_files": scanned.test_only_files,
        "token_occurrences": len(occurrences),
        "excluded_spellings": scanned.excluded_spellings,
        "inventory_entries": len(entries),
        "occurrences_by_role": dict(sorted(role_counts.items())),
        "public_success_producers": sum(len(hits[e["id"]]) for e in entries if e["role"] == "producer"),
        "paths": len(paths),
        "route_functions": len(inventory["route_functions"]),
        "own_obligations": len(obligation_ids),
        "exclusions": len(inventory["exclusions"]),
        "trust_base_items": len(inventory.get("trust_base", {}).get("items", [])),
        "helpers": tally(
            "pinned" if h.get("pinned") else "unpinned" for h in inventory.get("helpers", {}).get("items", [])
        ),
        "lean_path_level": tally(path_levels.values()),
        "lean_own_obligation_level": tally(
            ob["lean"]["level"] for p in inventory["paths"] for ob in p["obligations"]
        ),
        # Exact obligations by evidence tier (PLAN.md): a source projection is not an
        # implementation proof.
        "exact_by_checker": tally(
            (b.get("checker") if isinstance(b := ob["lean"].get("binding"), dict) else "unbound")
            for p in inventory["paths"] for ob in p["obligations"] if ob["lean"]["level"] == "exact"
        ),
    }
    return problems, stats


def derive_path_level(levels: list[str]) -> str:
    """Exact only if every obligation is exact; absent only if none corresponds at all.

    One partial lemma never makes a path more than `partial`.
    """
    if levels and all(level == "exact" for level in levels):
        return "exact"
    if all(level == "absent" for level in levels):
        return "absent"
    return "partial"


def tally(values) -> dict:
    out: dict[str, int] = {}
    for v in values:
        out[v] = out.get(v, 0) + 1
    return dict(sorted(out.items()))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", type=Path, default=DEFAULT_ROOT, help="repository root to check")
    parser.add_argument("--inventory", type=Path, default=INVENTORY)
    parser.add_argument("--dump", action="store_true", help="print every token occurrence and exit")
    parser.add_argument("--dump-routes", action="store_true",
                        help="print the current digest of every route function the inventory names")
    args = parser.parse_args(argv)
    try:
        inventory = load(args.inventory)
        if args.dump:
            src = args.root / inventory["scan"]["source_root"]
            for occ in scan(src, inventory["scan"]).occurrences:
                print(json.dumps({"file": occ.file, "line": occ.line, "item": occ.item,
                                  "token": occ.token, "snippet": occ.snippet,
                                  "following": occ.following}))
            return 0
        if args.dump_routes:
            src = args.root / inventory["scan"]["source_root"]
            digests = route_digests(src, inventory["scan"])
            for rf in inventory["route_functions"]:
                print(json.dumps({"id": rf["id"], "file": rf["file"], "item": rf["item"],
                                  "sha256": digests.get((rf["file"], rf["item"]))}))
            return 0
        problems, stats = check(args.root, inventory)
    except InventoryError as e:
        print(f"error: {e}", file=sys.stderr)
        return 2
    print(json.dumps(stats, indent=2))
    if problems:
        print(f"DRIFT: {len(problems)} problem(s)", file=sys.stderr)
        for p in problems:
            print(f"  - {p}", file=sys.stderr)
        return 1
    print("OK: every verdict-vocabulary occurrence is classified and every anchor resolves")
    return 0


if __name__ == "__main__":
    sys.exit(main())
