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
from datetime import date, datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ITEM_BASELINE = ROOT / "scripts" / "clippy_allow_item_baseline.json"
CRATE_BASELINE = ROOT / "scripts" / "clippy_allow_crate_baseline.json"

ALLOW_RE = re.compile(
    r"^[ \t]*#(?P<inner>!)?\[\s*"
    r"(?:(?:allow|expect)\s*\((?P<body>[^\]]*)\)"
    r"|cfg_attr\s*\((?P<cfg_body>[^\]]*)\))"
    r"\s*\]",
    re.MULTILINE,
)
CFG_ALLOW_RE = re.compile(r"(?:allow|expect)\s*\((?P<body>.*)\)", re.DOTALL)
CFG_ATTR_RE = re.compile(r"cfg_attr\s*\((?P<body>.*)\)", re.DOTALL)
CLIPPY_LINT_RE = re.compile(r"\bclippy::[a-z0-9_]+\b|(?<!::)\bwarnings\b")
META_RE = re.compile(
    r"reason=[^;]+;\s*expires=(?P<expires>\d{4}-\d{2}-\d{2});\s*owner=[\w-]+"
)
# Ignore trivia adjacent to the allow; line numbers are for diagnostics only.
ITEM_PREFIX_RE = re.compile(r"(?:\s+|//[^\n]*|#\[[^\]]*\])*")
FN_RE = re.compile(r"\bfn\s+(?:r#)?[A-Za-z_]\w*")
SKIP_DIRS = {".git", ".worktrees", "target", "node_modules", "dist", "build", "out", "coverage"}


def _split_top_level(text: str) -> list[str]:
    parts: list[str] = []
    depth = 0
    in_str = False
    escaped = False
    start = 0
    for idx, ch in enumerate(text):
        if in_str:
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == '"':
                in_str = False
            continue
        if ch == '"':
            in_str = True
        elif ch == "(":
            depth += 1
        elif ch == ")":
            depth = max(0, depth - 1)
        elif ch == "," and depth == 0:
            parts.append(text[start:idx].strip())
            start = idx + 1
    parts.append(text[start:].strip())
    return parts


def _extract_cfg_lint_bodies(cfg_body: str) -> list[str]:
    bodies: list[str] = []
    for attr in _split_top_level(cfg_body)[1:]:
        if allow_match := CFG_ALLOW_RE.fullmatch(attr):
            bodies.append(allow_match["body"])
        elif nested_cfg := CFG_ATTR_RE.fullmatch(attr):
            bodies.extend(_extract_cfg_lint_bodies(nested_cfg["body"]))
    return bodies


def _parse_iso_date(value: str) -> date:
    try:
        return date.fromisoformat(value)
    except ValueError as exc:
        raise argparse.ArgumentTypeError(f"invalid YYYY-MM-DD date: {value!r}") from exc


def scan(
    root: Path, today: date | None = None
) -> tuple[dict[str, list[int]], dict[str, set[str]], list[str]]:
    if today is None:
        today = datetime.now(timezone.utc).date()
    unannotated: dict[str, list[int]] = defaultdict(list)
    crates: dict[str, set[str]] = defaultdict(set)
    metadata_errors: list[str] = []
    for path in root.rglob("*.rs"):
        relative = path.relative_to(root)
        if any(part in SKIP_DIRS for part in relative.parts):
            continue
        text = path.read_text(encoding="utf-8")
        rel = relative.as_posix()
        for match in ALLOW_RE.finditer(text):
            raw_bodies = (
                [match["body"]]
                if match["body"] is not None
                else _extract_cfg_lint_bodies(match["cfg_body"])
            )
            lints: set[str] = set()
            for raw_body in raw_bodies:
                # The lint list precedes Rust's optional reason = "...", which
                # can mention other lints without actually disabling them.
                body = re.split(r"\breason\s*=", raw_body, maxsplit=1)[0]
                lints.update(CLIPPY_LINT_RE.findall(body))
            if not lints:
                continue
            if match["inner"]:
                crates[rel].update(lints)
                continue

            line = text.count("\n", 0, match.start()) + 1
            end_of_line = text.find("\n", match.end())
            if end_of_line < 0:
                end_of_line = len(text)
            tail = text[match.end() : end_of_line].strip()
            if tail.startswith("//"):
                meta = META_RE.fullmatch(tail[2:].strip())
                if meta:
                    expires_raw = meta["expires"]
                    lint_list = ", ".join(sorted(lints))
                    try:
                        expiry = date.fromisoformat(expires_raw)
                    except ValueError:
                        metadata_errors.append(
                            f"INVALID clippy allow expiry date: {rel}:{line} ({lint_list}, "
                            f"expires={expires_raw}). Use a valid YYYY-MM-DD calendar date."
                        )
                        continue
                    if expiry < today:
                        metadata_errors.append(
                            f"EXPIRED clippy allow metadata: {rel}:{line} ({lint_list}, "
                            f"expires={expires_raw} < today={today.isoformat()}). "
                            "Fix the lint or renew with a valid future expiry date."
                        )
                        continue
                    continue

            # Use the first source line of the annotated item, not its file
            # offset. Counts distinguish duplicate declarations (e.g. when
            # different impls define the same method).
            start = ITEM_PREFIX_RE.match(text, match.end()).end()
            declaration = text[start:].partition("\n")[0].partition("//")[0]
            function = FN_RE.search(declaration)
            site = " ".join((function[0] if function else declaration).split())
            for lint in lints:
                unannotated[f"{rel}::{lint}::{site}"].append(line)
    return unannotated, crates, metadata_errors


def write_baseline(path: Path, payload: dict) -> None:
    path.write_text(json.dumps(payload, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--write-baseline", action="store_true")
    parser.add_argument("--root", type=Path, default=ROOT)
    parser.add_argument("--item-baseline", type=Path, default=ITEM_BASELINE)
    parser.add_argument("--crate-baseline", type=Path, default=CRATE_BASELINE)
    parser.add_argument(
        "--today",
        type=_parse_iso_date,
        default=None,
        help="Override current UTC date (YYYY-MM-DD) for expiry checks.",
    )
    args = parser.parse_args(argv)

    items, crates, metadata_errors = scan(args.root, today=args.today)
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
    errors = list(metadata_errors)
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

    unused_items = expected_items - counts
    if unused_items:
        total_unused = unused_items.total()
        noun = "entry" if total_unused == 1 else "entries"
        print(
            f"warning: {total_unused} unused clippy allow item baseline {noun} "
            "(run with --write-baseline to prune):",
            file=sys.stderr,
        )
        for key, count in sorted(unused_items.items()):
            suffix = f" (x{count})" if count > 1 else ""
            print(f"  - {key}{suffix}", file=sys.stderr)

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
