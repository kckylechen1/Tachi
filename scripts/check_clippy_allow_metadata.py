#!/usr/bin/env python3
"""Ratchet: new clippy allows need reason/expiry/owner; crate-level list cannot grow quietly.

Why
---
The workspace has ~500 `#[allow(clippy::…)]` sites and only ~23 carry a trailing
reason. `tachi-server` also muted ~25 lints at crate level, which hid real
debt (including `too_many_arguments`). This script:

1. Inventories every item-level `#[allow(clippy::…)]`.
2. Rejects *new* sites that lack
   `// reason=...; expires=YYYY-MM-DD; owner=<login>`.
3. Pins the `tachi-server` crate-level allow list so new crate-wide mutes
   cannot land without updating the baseline deliberately.

Usage
-----
  python3 scripts/check_clippy_allow_metadata.py
  python3 scripts/check_clippy_allow_metadata.py --write-baseline
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ITEM_BASELINE = ROOT / "scripts" / "clippy_allow_item_baseline.json"
CRATE_BASELINE = ROOT / "scripts" / "clippy_allow_crate_baseline.json"

ITEM_ALLOW_RE = re.compile(
    r"#\[allow\((?P<body>[^\]]*)\)\](?P<comment>[^\n]*)",
    re.MULTILINE,
)
CRATE_ALLOW_RE = re.compile(r"#!\[allow\((?P<body>.*?)\)\]", re.DOTALL)
CLIPPY_LINT_RE = re.compile(r"clippy::[a-z0-9_]+")
META_RE = re.compile(
    r"reason=(?P<reason>[^;]+);\s*expires=(?P<expires>\d{4}-\d{2}-\d{2});\s*owner=(?P<owner>[\w-]+)"
)
FN_AFTER_RE = re.compile(
    r"\n(?:[ \t]*#\[[^\]]+\]\n)*[ \t]*(?:async\s+)?fn\s+(?P<fn>\w+)",
)
SKIP_DIRS = {".git", "target", "node_modules", "dist", "build", "out", "coverage"}
SERVER_LIB = Path("crates/tachi-server/src/lib.rs")


def iter_rust_files(root: Path):
    for path in root.rglob("*.rs"):
        if any(part in SKIP_DIRS for part in path.parts):
            continue
        yield path


def clippy_lints(body: str) -> list[str]:
    return CLIPPY_LINT_RE.findall(body)


def scan_item_allows(root: Path) -> dict[str, dict]:
    sites: dict[str, dict] = {}
    for path in iter_rust_files(root):
        text = path.read_text(encoding="utf-8", errors="replace")
        rel = path.relative_to(root).as_posix()
        for match in ITEM_ALLOW_RE.finditer(text):
            lints = clippy_lints(match.group("body"))
            if not lints:
                continue
            comment = (match.group("comment") or "").strip()
            if comment.startswith("//"):
                comment = comment[2:].strip()
            after = text[match.end() : match.end() + 240]
            fn_match = FN_AFTER_RE.match(after)
            fn_name = fn_match.group("fn") if fn_match else "_"
            # One key per lint at a site so adding a lint to an existing
            # attribute still trips the ratchet.
            line = text[: match.start()].count("\n") + 1
            for lint in lints:
                key = f"{rel}:{line}:{fn_name}:{lint}"
                sites[key] = {
                    "file": rel,
                    "line": line,
                    "fn": fn_name,
                    "lint": lint,
                    "comment": comment,
                    "has_metadata": bool(META_RE.search(comment)),
                }
    return sites


def scan_crate_allows(root: Path) -> dict[str, list[str]]:
    crates: dict[str, list[str]] = {}
    for path in iter_rust_files(root):
        text = path.read_text(encoding="utf-8", errors="replace")
        rel = path.relative_to(root).as_posix()
        for match in CRATE_ALLOW_RE.finditer(text):
            lints = sorted(set(clippy_lints(match.group("body"))))
            if not lints:
                continue
            crates[rel] = lints
    return crates


def write_item_baseline(path: Path, sites: dict[str, dict]) -> None:
    payload = {
        "version": 1,
        "description": (
            "Grandfathered item-level #[allow(clippy::…)] sites. "
            "New sites need // reason=...; expires=YYYY-MM-DD; owner=<login>."
        ),
        "sites": sorted(sites),
    }
    path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")


def write_crate_baseline(path: Path, crates: dict[str, list[str]]) -> None:
    payload = {
        "version": 1,
        "description": (
            "Pinned crate-level clippy allow lists. Adding a lint requires an "
            "intentional baseline update plus a reason in the PR."
        ),
        "crates": {key: crates[key] for key in sorted(crates)},
    }
    path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--write-baseline", action="store_true")
    parser.add_argument("--root", type=Path, default=ROOT)
    parser.add_argument("--item-baseline", type=Path, default=ITEM_BASELINE)
    parser.add_argument("--crate-baseline", type=Path, default=CRATE_BASELINE)
    args = parser.parse_args(argv)

    item_sites = scan_item_allows(args.root)
    crate_allows = scan_crate_allows(args.root)

    if args.write_baseline:
        write_item_baseline(args.item_baseline, item_sites)
        write_crate_baseline(args.crate_baseline, crate_allows)
        print(
            f"wrote {len(item_sites)} item sites and "
            f"{len(crate_allows)} crate allow lists"
        )
        return 0

    errors: list[str] = []

    if not args.item_baseline.is_file() or not args.crate_baseline.is_file():
        print("missing baseline file(s)", file=sys.stderr)
        return 2

    item_baseline = set(json.loads(args.item_baseline.read_text())["sites"])
    crate_baseline = json.loads(args.crate_baseline.read_text())["crates"]

    for key, info in sorted(item_sites.items()):
        if key in item_baseline:
            continue
        if info["has_metadata"]:
            continue
        errors.append(
            f"NEW clippy allow without metadata: {key}. "
            f"Add `// reason=...; expires=YYYY-MM-DD; owner=<login>` "
            f"or fix the lint; then update {args.item_baseline.name}."
        )

    for rel, lints in sorted(crate_allows.items()):
        expected = crate_baseline.get(rel)
        if expected is None:
            errors.append(
                f"NEW crate-level clippy allow list at {rel}: {lints}. "
                f"Prefer item-level allows with metadata; if a crate-level "
                f"mute is unavoidable, update {args.crate_baseline.name} "
                f"deliberately in the same PR."
            )
            continue
        added = sorted(set(lints) - set(expected))
        if added:
            errors.append(
                f"crate-level allow list grew in {rel}: added {added}. "
                f"Shrink debt instead, or update {args.crate_baseline.name} "
                f"with an explicit PR rationale."
            )

    # Ensure the known tachi-server list is still present (baseline drift guard).
    if SERVER_LIB.as_posix() not in crate_allows and SERVER_LIB.as_posix() in crate_baseline:
        errors.append(
            f"missing expected crate-level allow block at {SERVER_LIB.as_posix()}"
        )

    if errors:
        print("clippy allow metadata ratchet FAILED:", file=sys.stderr)
        for err in errors:
            print(f"  - {err}", file=sys.stderr)
        return 1

    removed = len(item_baseline - set(item_sites))
    print(
        f"clippy allow metadata ratchet OK: {len(item_sites)} item sites, "
        f"{len(crate_allows)} crate lists "
        f"({removed} item sites removed since baseline)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
