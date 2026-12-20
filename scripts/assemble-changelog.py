#!/usr/bin/env python3
"""Validate and assemble changelog.d/ fragments into CHANGELOG.md.

Standard library only; runs offline on the caller's machine.

Usage:
  python3 scripts/assemble-changelog.py --check
  python3 scripts/assemble-changelog.py --unreleased
  python3 scripts/assemble-changelog.py --release 0.4.3 [--date YYYY-MM-DD]
"""

from __future__ import annotations

import argparse
import datetime as dt
from pathlib import Path
import re
import sys

VALID_CATEGORIES = [
    "New",
    "Changed",
    "Fixed",
    "Deprecated",
    "Removed",
    "Security",
]
CATEGORY_RE = re.compile(r"^###\s+([A-Za-z]+)\s*$")
BULLET_RE = re.compile(r"^- .+")


def repo_root() -> Path:
    return Path(__file__).resolve().parent.parent


def list_fragments(changelog_dir: Path) -> list[Path]:
    if not changelog_dir.is_dir():
        return []
    return sorted(
        p
        for p in changelog_dir.iterdir()
        if p.is_file() and p.suffix == ".md" and p.name.lower() != "readme.md"
    )


def parse_fragment(path: Path) -> dict[str, list[str]]:
    text = path.read_text(encoding="utf-8")
    sections: dict[str, list[str]] = {}
    current_cat: str | None = None
    current_item: list[str] = []

    def flush_item() -> None:
        nonlocal current_item
        if current_item:
            assert current_cat is not None
            sections.setdefault(current_cat, []).append("\n".join(current_item).rstrip())
            current_item = []

    for lineno, raw_line in enumerate(text.splitlines(), start=1):
        line = raw_line.rstrip()
        if not line:
            if current_item:
                current_item.append("")
            continue
        m = CATEGORY_RE.match(line)
        if m:
            flush_item()
            cat = m.group(1)
            if cat not in VALID_CATEGORIES:
                raise ValueError(
                    f"{path.name}:{lineno}: unknown category '### {cat}' "
                    f"(expected one of: {', '.join(VALID_CATEGORIES)})"
                )
            current_cat = cat
            continue
        if BULLET_RE.match(line):
            if current_cat is None:
                raise ValueError(
                    f"{path.name}:{lineno}: bullet entry before any '### <Category>' heading"
                )
            flush_item()
            current_item = [line]
            continue
        if current_item and (raw_line.startswith("  ") or raw_line.startswith("\t")):
            current_item.append(line)
            continue
        raise ValueError(
            f"{path.name}:{lineno}: expected '### <Category>', '- <entry>', or indented continuation"
        )

    flush_item()
    if not any(sections.values()):
        raise ValueError(f"{path.name}: fragment contains no changelog entries")
    return sections


def merge_into_changelog(
    changelog_path: Path,
    grouped: dict[str, list[str]],
    release: str | None,
    release_date: str | None,
) -> str:
    existing = changelog_path.read_text(encoding="utf-8")
    lines = existing.splitlines()

    if not lines or not lines[0].startswith("# "):
        raise ValueError(f"{changelog_path}: expected top-level '# Changelog' heading")

    unreleased_idx: int | None = None
    for i, line in enumerate(lines):
        if line.strip() == "## Unreleased":
            unreleased_idx = i
            break

    # Extract existing entries under ## Unreleased if present.
    existing_unreleased: dict[str, list[str]] = {}
    if unreleased_idx is not None:
        next_h2 = len(lines)
        for i in range(unreleased_idx + 1, len(lines)):
            if lines[i].startswith("## "):
                next_h2 = i
                break
        block = "\n".join(lines[unreleased_idx + 1 : next_h2]).strip()
        if block:
            # Parse existing categories under Unreleased.
            cur_cat: str | None = None
            cur_item: list[str] = []

            def flush_existing() -> None:
                nonlocal cur_item
                if cur_item and cur_cat is not None:
                    existing_unreleased.setdefault(cur_cat, []).append(
                        "\n".join(cur_item).rstrip()
                    )
                    cur_item = []

            for raw in block.splitlines():
                m = CATEGORY_RE.match(raw.strip())
                if m:
                    flush_existing()
                    cur_cat = m.group(1)
                elif BULLET_RE.match(raw):
                    flush_existing()
                    cur_item = [raw.rstrip()]
                elif cur_item:
                    cur_item.append(raw.rstrip())
            flush_existing()
        prefix = lines[:unreleased_idx]
        suffix = lines[next_h2:]
    else:
        first_h2 = len(lines)
        for i in range(1, len(lines)):
            if lines[i].startswith("## "):
                first_h2 = i
                break
        prefix = lines[:first_h2]
        suffix = lines[first_h2:]

    combined: dict[str, list[str]] = {}
    for cat in VALID_CATEGORIES:
        items = list(grouped.get(cat, [])) + list(existing_unreleased.get(cat, []))
        if items:
            combined[cat] = items
    # Preserve any non-standard existing categories already in CHANGELOG.md.
    for cat, items in existing_unreleased.items():
        if cat not in combined and items:
            combined[cat] = list(items)

    body_lines: list[str] = []
    for cat, items in combined.items():
        body_lines.append(f"### {cat}")
        body_lines.append("")
        body_lines.extend(items)
        body_lines.append("")

    while prefix and prefix[-1] == "":
        prefix.pop()
    while suffix and suffix[0] == "":
        suffix.pop(0)

    out: list[str] = list(prefix)
    out.append("")
    if release:
        date_str = release_date or dt.date.today().isoformat()
        out.append("## Unreleased")
        out.append("")
        out.append(f"## {release} ({date_str})")
        out.append("")
        out.extend(body_lines)
    else:
        out.append("## Unreleased")
        out.append("")
        out.extend(body_lines)

    if suffix:
        if out and out[-1] != "":
            out.append("")
        out.extend(suffix)

    return "\n".join(out).rstrip() + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Validate or assemble changelog.d/ fragments into CHANGELOG.md."
    )
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument(
        "--check",
        action="store_true",
        help="Validate all fragments in changelog.d/ without modifying files.",
    )
    mode.add_argument(
        "--unreleased",
        action="store_true",
        help="Fold fragments into the ## Unreleased section of CHANGELOG.md and delete them.",
    )
    mode.add_argument(
        "--release",
        metavar="VERSION",
        help="Promote ## Unreleased plus all fragments into a new ## VERSION heading.",
    )
    parser.add_argument(
        "--date",
        help="Release date (YYYY-MM-DD) for --release; defaults to today.",
    )
    parser.add_argument(
        "--dir",
        type=Path,
        default=None,
        help="Override changelog.d directory (default: <repo>/changelog.d).",
    )
    parser.add_argument(
        "--changelog",
        type=Path,
        default=None,
        help="Override CHANGELOG.md path (default: <repo>/CHANGELOG.md).",
    )
    args = parser.parse_args(argv)

    root = repo_root()
    changelog_dir = args.dir or (root / "changelog.d")
    changelog_path = args.changelog or (root / "CHANGELOG.md")

    fragments = list_fragments(changelog_dir)
    grouped: dict[str, list[str]] = {}
    errors: list[str] = []
    for frag in fragments:
        try:
            parsed = parse_fragment(frag)
        except ValueError as exc:
            errors.append(str(exc))
            continue
        for cat, items in parsed.items():
            grouped.setdefault(cat, []).extend(items)

    if errors:
        for err in errors:
            print(f"error: {err}", file=sys.stderr)
        return 1

    if args.check:
        print(f"ok: validated {len(fragments)} changelog fragment(s)")
        return 0

    if not fragments and not args.release:
        print("nothing to assemble: changelog.d/ has no fragments")
        return 0

    updated = merge_into_changelog(changelog_path, grouped, args.release, args.date)
    changelog_path.write_text(updated, encoding="utf-8")
    for frag in fragments:
        frag.unlink()
    action = f"release {args.release}" if args.release else "Unreleased"
    print(f"assembled {len(fragments)} fragment(s) into {changelog_path.name} ({action})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
