#!/usr/bin/env python3
"""Reject untracked Clippy mutes without metadata.

Direct item-level allows require a trailing
`// reason=...; expires=YYYY-MM-DD; owner=<login>` unless grandfathered.
Crate-level allows can shrink; adding one requires an explicit baseline update.
Use --write-baseline only for an intentional debt-baseline change.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from collections import Counter, defaultdict
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ITEM_BASELINE = ROOT / "scripts" / "clippy_allow_item_baseline.json"
CRATE_BASELINE = ROOT / "scripts" / "clippy_allow_crate_baseline.json"

ALLOW_RE = re.compile(
    r"^[ \t]*#(?P<inner>!)?\[\s*allow\s*\((?P<body>[^\]]*)\)\s*\]",
    re.MULTILINE,
)
CLIPPY_LINT_RE = re.compile(r"\bclippy::[a-z0-9_]+\b")
META_RE = re.compile(
    r"reason=[^;]+;\s*expires=\d{4}-\d{2}-\d{2};\s*owner=[\w-]+"
)
# Ignore trivia adjacent to the allow; line numbers are for diagnostics only.
ITEM_PREFIX_RE = re.compile(r"(?:\s+|//[^\n]*|#\[[^\]]*\])*")
FN_RE = re.compile(r"\bfn\s+(?:r#)?[A-Za-z_]\w*")
SKIP_DIRS = {".git", ".worktrees", "target", "node_modules", "dist", "build", "out", "coverage"}


def scan(root: Path) -> tuple[dict[str, list[int]], dict[str, set[str]]]:
    unannotated: dict[str, list[int]] = defaultdict(list)
    crates: dict[str, set[str]] = defaultdict(set)
    for path in root.rglob("*.rs"):
        relative = path.relative_to(root)
        if any(part in SKIP_DIRS for part in relative.parts):
            continue
        text = path.read_text(encoding="utf-8")
        rel = relative.as_posix()
        for match in ALLOW_RE.finditer(text):
            # The lint list precedes Rust's optional reason = "...", which
            # can mention other lints without actually disabling them.
            body = re.split(r"\breason\s*=", match["body"], maxsplit=1)[0]
            lints = set(CLIPPY_LINT_RE.findall(body))
            if not lints:
                continue
            if match["inner"]:
                crates[rel].update(lints)
                continue

            end_of_line = text.find("\n", match.end())
            if end_of_line < 0:
                end_of_line = len(text)
            tail = text[match.end() : end_of_line].strip()
            if tail.startswith("//") and META_RE.fullmatch(tail[2:].strip()):
                continue

            # Use the first source line of the annotated item, not its file
            # offset. Counts distinguish duplicate declarations (e.g. when
            # different impls define the same method).
            start = ITEM_PREFIX_RE.match(text, match.end()).end()
            declaration = text[start:].partition("\n")[0].partition("//")[0]
            function = FN_RE.search(declaration)
            site = " ".join((function[0] if function else declaration).split())
            line = text.count("\n", 0, match.start()) + 1
            for lint in lints:
                unannotated[f"{rel}::{lint}::{site}"].append(line)
    return unannotated, crates


def write_baseline(path: Path, payload: dict) -> None:
    path.write_text(json.dumps(payload, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--write-baseline", action="store_true")
    parser.add_argument("--root", type=Path, default=ROOT)
    parser.add_argument("--item-baseline", type=Path, default=ITEM_BASELINE)
    parser.add_argument("--crate-baseline", type=Path, default=CRATE_BASELINE)
    args = parser.parse_args(argv)

    items, crates = scan(args.root)
    counts = Counter({key: len(lines) for key, lines in items.items()})
    if args.write_baseline:
        write_baseline(
            args.item_baseline,
            {"version": 2, "sites": counts},
        )
        write_baseline(
            args.crate_baseline,
            {"version": 1, "crates": {rel: sorted(lints) for rel, lints in crates.items()}},
        )
        return 0

    item_baseline = json.loads(args.item_baseline.read_text(encoding="utf-8"))
    crate_baseline = json.loads(args.crate_baseline.read_text(encoding="utf-8"))
    if item_baseline["version"] != 2 or crate_baseline["version"] != 1:
        parser.error("unsupported Clippy allow baseline version")

    expected_items = Counter(item_baseline["sites"])
    expected_crates = crate_baseline["crates"]
    errors = []
    for key, excess in sorted((counts - expected_items).items()):
        rel, rest = key.split("::", 1)
        for line in items[key][-excess:]:
            errors.append(
                f"NEW clippy allow without metadata: {rel}:{line} ({rest}). "
                "Add `// reason=...; expires=YYYY-MM-DD; owner=<login>` or fix the lint."
            )
    for rel, lints in sorted(crates.items()):
        added = sorted(lints - set(expected_crates.get(rel, [])))
        if added:
            errors.append(
                f"crate-level allow list grew in {rel}: added {added}. "
                "Prefer an item-level allow with metadata or explicitly review the baseline change."
            )

    if errors:
        print("clippy allow metadata ratchet FAILED:", file=sys.stderr)
        for error in errors:
            print(f"  - {error}", file=sys.stderr)
        return 1

    print(
        f"clippy allow metadata ratchet OK: {counts.total()} grandfathered item allows, "
        f"{len(crates)} crate lists"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
