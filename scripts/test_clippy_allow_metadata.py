#!/usr/bin/env python3
"""Behavioral coverage for scripts/check_clippy_allow_metadata.py."""

from __future__ import annotations

import json
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("check_clippy_allow_metadata.py")

BARE = """\
#[allow(clippy::too_many_arguments)]
fn bloated(a: i32, b: i32, c: i32, d: i32, e: i32, f: i32, g: i32, h: i32) {}
"""

META = """\
#[allow(clippy::too_many_arguments)] // reason=context struct TBD; expires=2027-03-01; owner=kckylechen1
fn bloated(a: i32, b: i32, c: i32, d: i32, e: i32, f: i32, g: i32, h: i32) {}
"""

CRATE_MUTE = """\
#![allow(clippy::too_many_arguments, clippy::useless_format)]

fn main() {}
"""


def run(root: Path, item: Path, crate: Path, *extra: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [
            "python3",
            str(SCRIPT),
            "--root",
            str(root),
            "--item-baseline",
            str(item),
            "--crate-baseline",
            str(crate),
            *extra,
        ],
        text=True,
        capture_output=True,
        check=False,
    )


class ClippyAllowMetadataTests(unittest.TestCase):
    def test_bare_new_item_allow_fails(self):
        """Past mistake: mute too_many_arguments with no reason/expiry/owner."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "crates").mkdir()
            (root / "crates" / "x.rs").write_text(BARE, encoding="utf-8")
            item = root / "item.json"
            crate = root / "crate.json"
            item.write_text(json.dumps({"version": 1, "sites": []}) + "\n")
            crate.write_text(json.dumps({"version": 1, "crates": {}}) + "\n")
            result = run(root, item, crate)
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            self.assertIn("NEW clippy allow without metadata", result.stderr)
            self.assertIn("too_many_arguments", result.stderr)

    def test_metadata_new_item_allow_passes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "crates").mkdir()
            (root / "crates" / "x.rs").write_text(META, encoding="utf-8")
            item = root / "item.json"
            crate = root / "crate.json"
            item.write_text(json.dumps({"version": 1, "sites": []}) + "\n")
            crate.write_text(json.dumps({"version": 1, "crates": {}}) + "\n")
            result = run(root, item, crate)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_crate_level_growth_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "crates/tachi-server/src").mkdir(parents=True)
            (root / "crates/tachi-server/src/lib.rs").write_text(CRATE_MUTE, encoding="utf-8")
            item = root / "item.json"
            crate = root / "crate.json"
            item.write_text(json.dumps({"version": 1, "sites": []}) + "\n")
            crate.write_text(
                json.dumps(
                    {
                        "version": 1,
                        "crates": {
                            "crates/tachi-server/src/lib.rs": ["clippy::too_many_arguments"]
                        },
                    }
                )
                + "\n"
            )
            result = run(root, item, crate)
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            self.assertIn("crate-level allow list grew", result.stderr)
            self.assertIn("useless_format", result.stderr)


if __name__ == "__main__":
    unittest.main()
