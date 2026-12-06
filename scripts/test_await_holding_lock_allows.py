#!/usr/bin/env python3
"""Behavioral coverage for scripts/check_await_holding_lock_allows.py."""

from __future__ import annotations

import json
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("check_await_holding_lock_allows.py")

LEGACY_FIXTURE = """\
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn holds_sync_mutex_across_await() {
    let _guard = LOCK.lock().unwrap();
    something().await;
}
"""

METADATA_FIXTURE = """\
#[tokio::test]
#[allow(clippy::await_holding_lock)] // reason=PATH fixture until lock_async migration; expires=2027-03-01; owner=kckylechen1
async fn documented_survivor() {
    let _guard = LOCK.lock().unwrap();
    something().await;
}
"""

MIGRATED_FIXTURE = """\
#[tokio::test]
async fn uses_shared_async_lock() {
    let _guard = tachi_llm::test_support::global_test_lock().lock_async().await;
    something().await;
}
"""


def run_checker(root: Path, baseline: Path, *extra: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["python3", str(SCRIPT), "--root", str(root), "--baseline", str(baseline), *extra],
        text=True,
        capture_output=True,
        check=False,
    )


class AwaitHoldingLockRatchetTests(unittest.TestCase):
    def test_legacy_new_site_without_metadata_fails(self):
        """The past mistake: a fresh allow with no reason/expiry/owner."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "crates").mkdir()
            (root / "crates" / "bad.rs").write_text(LEGACY_FIXTURE, encoding="utf-8")
            baseline = root / "baseline.json"
            baseline.write_text(
                json.dumps({"version": 1, "sites": []}) + "\n", encoding="utf-8"
            )
            result = run_checker(root, baseline)
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            self.assertIn("NEW await_holding_lock allow without metadata", result.stderr)
            self.assertIn("holds_sync_mutex_across_await", result.stderr)

    def test_new_site_with_metadata_passes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "crates").mkdir()
            (root / "crates" / "ok.rs").write_text(METADATA_FIXTURE, encoding="utf-8")
            baseline = root / "baseline.json"
            baseline.write_text(
                json.dumps({"version": 1, "sites": []}) + "\n", encoding="utf-8"
            )
            result = run_checker(root, baseline)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_grandfathered_site_passes_without_metadata(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "crates").mkdir()
            (root / "crates" / "old.rs").write_text(LEGACY_FIXTURE, encoding="utf-8")
            baseline = root / "baseline.json"
            key = "crates/old.rs::holds_sync_mutex_across_await"
            baseline.write_text(
                json.dumps({"version": 1, "sites": [key]}) + "\n", encoding="utf-8"
            )
            result = run_checker(root, baseline)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_migrated_off_allow_is_not_an_error(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "crates").mkdir()
            (root / "crates" / "good.rs").write_text(MIGRATED_FIXTURE, encoding="utf-8")
            baseline = root / "baseline.json"
            baseline.write_text(
                json.dumps(
                    {
                        "version": 1,
                        "sites": ["crates/good.rs::uses_shared_async_lock"],
                    }
                )
                + "\n",
                encoding="utf-8",
            )
            result = run_checker(root, baseline)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn("1 removed", result.stdout)

    def test_write_baseline_captures_current_sites(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "crates").mkdir()
            (root / "crates" / "old.rs").write_text(LEGACY_FIXTURE, encoding="utf-8")
            baseline = root / "baseline.json"
            result = run_checker(root, baseline, "--write-baseline")
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            data = json.loads(baseline.read_text(encoding="utf-8"))
            self.assertEqual(data["version"], 1)
            self.assertEqual(
                data["sites"], ["crates/old.rs::holds_sync_mutex_across_await"]
            )


if __name__ == "__main__":
    unittest.main()
