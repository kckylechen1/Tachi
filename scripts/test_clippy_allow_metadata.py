#!/usr/bin/env python3
"""Behavioral coverage for scripts/check_clippy_allow_metadata.py."""

from __future__ import annotations

import json
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("check_clippy_allow_metadata.py")


def empty_baselines(root: Path) -> tuple[Path, Path]:
    item, crate = root / "item.json", root / "crate.json"
    item.write_text(json.dumps({"version": 2, "sites": {}}), encoding="utf-8")
    crate.write_text(json.dumps({"version": 1, "crates": {}}), encoding="utf-8")
    return item, crate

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
            item, crate = empty_baselines(root)
            result = run(root, item, crate)
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            self.assertIn("NEW clippy allow without metadata", result.stderr)
            self.assertIn("too_many_arguments", result.stderr)

    def test_metadata_new_item_allow_passes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "crates").mkdir()
            (root / "crates" / "x.rs").write_text(META, encoding="utf-8")
            item, crate = empty_baselines(root)
            result = run(root, item, crate)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_legacy_allow_survives_line_shifts(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / "lib.rs"
            source.write_text(BARE, encoding="utf-8")
            item, crate = empty_baselines(root)
            setup = run(root, item, crate, "--write-baseline")
            self.assertEqual(setup.returncode, 0, setup.stderr)
            source.write_text("// Unrelated comment.\n\n" + BARE, encoding="utf-8")
            result = run(root, item, crate)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_same_name_in_other_impl_does_not_hide_added_allow(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / "lib.rs"
            source.write_text("impl A {\n" + BARE + "}\n", encoding="utf-8")
            item, crate = empty_baselines(root)
            setup = run(root, item, crate, "--write-baseline")
            self.assertEqual(setup.returncode, 0, setup.stderr)
            source.write_text(source.read_text() + "impl B {\n" + BARE + "}\n")
            result = run(root, item, crate)
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            self.assertIn("NEW clippy allow without metadata", result.stderr)

    def test_grouped_await_holding_lock_on_pub_async_fn_is_caught(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "lib.rs").write_text(
                "#[allow(clippy::too_many_arguments, clippy::await_holding_lock)]\n"
                "pub async fn new_fixture() {}\n",
                encoding="utf-8",
            )
            item, crate = empty_baselines(root)
            result = run(root, item, crate)
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            self.assertIn("await_holding_lock", result.stderr)

    def test_crate_level_growth_across_two_blocks_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / "lib.rs"
            source.write_text(CRATE_MUTE, encoding="utf-8")
            item, crate = empty_baselines(root)
            setup = run(root, item, crate, "--write-baseline")
            self.assertEqual(setup.returncode, 0, setup.stderr)
            source.write_text(
                "#![allow(clippy::let_and_return)]\n" + CRATE_MUTE, encoding="utf-8"
            )
            result = run(root, item, crate)
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            self.assertIn("let_and_return", result.stderr)

    def test_deleting_final_crate_block_is_allowed(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / "crates/tachi-server/src/lib.rs"
            source.parent.mkdir(parents=True)
            source.write_text(CRATE_MUTE, encoding="utf-8")
            item, crate = empty_baselines(root)
            setup = run(root, item, crate, "--write-baseline")
            self.assertEqual(setup.returncode, 0, setup.stderr)
            source.write_text("fn main() {}\n", encoding="utf-8")
            result = run(root, item, crate)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
