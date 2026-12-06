#!/usr/bin/env python3
"""Ratchet: no new clippy::await_holding_lock allows without metadata.

Why
---
Tests historically serialized process-wide env/PATH with std::sync::Mutex and
held the guard across `.await`, which requires `#[allow(clippy::await_holding_lock)]`.
That allow proliferated to ~400 sites. The shared replacement is
`tachi_llm::test_support::global_test_lock().lock_async().await`.

This script fails CI when a *new* allow site appears that is not in the
grandfathered inventory and lacks a trailing metadata comment:

  // reason=...; expires=YYYY-MM-DD; owner=<github-login>

Survivors already inventoried may keep their existing comments; new sites must
carry the structured metadata (or be migrated off the allow onto lock_async).

Usage
-----
  python3 scripts/check_await_holding_lock_allows.py
  python3 scripts/check_await_holding_lock_allows.py --write-baseline
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BASELINE_PATH = ROOT / "scripts" / "await_holding_lock_allow_baseline.json"
ALLOW_RE = re.compile(
    r"#\[allow\(clippy::await_holding_lock\)\](?P<comment>[^\n]*)\n"
    r"(?:[ \t]*#\[[^\]]+\]\n)*"
    r"[ \t]*(?P<async>async\s+)?fn\s+(?P<fn>\w+)",
    re.MULTILINE,
)
META_RE = re.compile(
    r"reason=(?P<reason>[^;]+);\s*expires=(?P<expires>\d{4}-\d{2}-\d{2});\s*owner=(?P<owner>[\w-]+)"
)
SKIP_DIRS = {".git", "target", "node_modules", "dist", "build", "out", "coverage"}


def iter_rust_files(root: Path):
    for path in root.rglob("*.rs"):
        if any(part in SKIP_DIRS for part in path.parts):
            continue
        yield path


def site_key(rel: str, fn_name: str) -> str:
    return f"{rel}::{fn_name}"


def scan(root: Path) -> dict[str, dict]:
    sites: dict[str, dict] = {}
    for path in iter_rust_files(root):
        text = path.read_text(encoding="utf-8", errors="replace")
        rel = path.relative_to(root).as_posix()
        for match in ALLOW_RE.finditer(text):
            fn_name = match.group("fn")
            comment = (match.group("comment") or "").strip()
            if comment.startswith("//"):
                comment = comment[2:].strip()
            key = site_key(rel, fn_name)
            line = text[: match.start()].count("\n") + 1
            meta = META_RE.search(comment)
            sites[key] = {
                "file": rel,
                "fn": fn_name,
                "line": line,
                "comment": comment,
                "has_metadata": bool(meta),
                "async": bool(match.group("async")),
            }
    return sites


def load_baseline(path: Path) -> set[str]:
    data = json.loads(path.read_text(encoding="utf-8"))
    if data.get("version") != 1:
        raise SystemExit(f"unsupported baseline version in {path}")
    return set(data["sites"])


def write_baseline(path: Path, sites: dict[str, dict]) -> None:
    payload = {
        "version": 1,
        "description": (
            "Grandfathered #[allow(clippy::await_holding_lock)] sites. "
            "New sites must use tachi_llm::test_support::lock_async or carry "
            "reason=...; expires=YYYY-MM-DD; owner=... metadata."
        ),
        "sites": sorted(sites),
    }
    path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--write-baseline",
        action="store_true",
        help="Rewrite the grandfathered inventory from the current tree",
    )
    parser.add_argument(
        "--root",
        type=Path,
        default=ROOT,
        help="Repository root (default: parent of scripts/)",
    )
    parser.add_argument(
        "--baseline",
        type=Path,
        default=BASELINE_PATH,
        help="Baseline JSON path",
    )
    args = parser.parse_args(argv)

    sites = scan(args.root)
    if args.write_baseline:
        write_baseline(args.baseline, sites)
        print(f"wrote {len(sites)} sites to {args.baseline}")
        return 0

    if not args.baseline.is_file():
        print(f"missing baseline: {args.baseline}", file=sys.stderr)
        return 2

    baseline = load_baseline(args.baseline)
    current = set(sites)
    removed = sorted(baseline - current)
    added = sorted(current - baseline)

    errors: list[str] = []
    for key in added:
        info = sites[key]
        if info["has_metadata"]:
            continue
        errors.append(
            f"NEW await_holding_lock allow without metadata: {key} "
            f"(line {info['line']}). Migrate to "
            f"tachi_llm::test_support::global_test_lock().lock_async().await "
            f"or add trailing `// reason=...; expires=YYYY-MM-DD; owner=<login>` "
            f"and update scripts/await_holding_lock_allow_baseline.json."
        )

    if errors:
        print("await_holding_lock allow ratchet FAILED:", file=sys.stderr)
        for err in errors:
            print(f"  - {err}", file=sys.stderr)
        return 1

    print(
        f"await_holding_lock allow ratchet OK: "
        f"{len(current)} sites ({len(added)} new-with-metadata, "
        f"{len(removed)} removed since baseline)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
