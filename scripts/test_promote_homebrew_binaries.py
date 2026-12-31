"""Behavioral tests for scripts/promote_homebrew_binaries.sh.

Exercises local SHA-256 verification, --dry-run reporting, dual-asset upload
(tarball + SHASUMS256), and generated tap README verification instructions
using a stubbed `gh` binary and a local bare git repository.
"""

from __future__ import annotations

import hashlib
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts/promote_homebrew_binaries.sh"
VERSION = "9.9.9"
TRIPLE = "aarch64-apple-darwin"
ASSET_NAME = f"tachi-v{VERSION}-{TRIPLE}.tar.gz"
SHASUMS_NAME = f"tachi-v{VERSION}-SHASUMS256.txt"


@unittest.skipUnless(shutil.which("shasum"), "shasum is required by promote_homebrew_binaries.sh")
class PromoteHomebrewBinariesTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tempdir = tempfile.TemporaryDirectory()
        self.root = Path(self.tempdir.name)
        self.fake_bin = self.root / "fake-bin"
        self.fake_bin.mkdir()
        self.fixtures = self.root / "fixtures"
        self.fixtures.mkdir()
        self.gh_log = self.root / "gh.log"

        self.tarball = self.fixtures / ASSET_NAME
        self.tarball.write_bytes(b"fake-tarball-payload")
        self.digest = hashlib.sha256(self.tarball.read_bytes()).hexdigest()
        self.shasums = self.fixtures / SHASUMS_NAME
        self.shasums.write_text(f"{self.digest}  {ASSET_NAME}\n", encoding="utf-8")

        self.tap_remote = self.root / "tap-remote.git"
        self._init_tap_remote()
        self._write_fake_gh()

    def tearDown(self) -> None:
        self.tempdir.cleanup()

    def _init_tap_remote(self) -> None:
        subprocess.run(["git", "init", "--bare", "-b", "main", str(self.tap_remote)], check=True, capture_output=True)
        seed = self.root / "tap-seed"
        subprocess.run(["git", "clone", str(self.tap_remote), str(seed)], check=True, capture_output=True)
        (seed / "Formula").mkdir()
        shutil.copy(ROOT / "scripts/fixtures/homebrew-tachi.rb.fixture", seed / "Formula/tachi.rb")
        (seed / "README.md").write_text("# old readme\n", encoding="utf-8")
        subprocess.run(["git", "-C", str(seed), "config", "user.name", "test"], check=True)
        subprocess.run(["git", "-C", str(seed), "config", "user.email", "test@example.com"], check=True)
        subprocess.run(["git", "-C", str(seed), "add", "."], check=True)
        subprocess.run(["git", "-C", str(seed), "commit", "-m", "init"], check=True, capture_output=True)
        subprocess.run(["git", "-C", str(seed), "push", "origin", "HEAD:main"], check=True, capture_output=True)

    def _write_fake_gh(self) -> None:
        gh_path = self.fake_bin / "gh"
        gh_path.write_text(
            f"""#!/usr/bin/env bash
set -euo pipefail
printf '%s\\n' "$*" >> "{self.gh_log}"
cmd="${{1:-}}"
sub="${{2:-}}"
if [[ "$cmd" == "release" && "$sub" == "download" ]]; then
  shift 2
  pattern=""
  dest="."
  while [[ $# -gt 0 ]]; do
    case "$1" in
      -p) pattern="$2"; shift 2 ;;
      -D) dest="$2"; shift 2 ;;
      *) shift ;;
    esac
  done
  cp "{self.fixtures}/$pattern" "$dest/$pattern"
  exit 0
fi
if [[ "$cmd" == "release" && "$sub" == "view" ]]; then
  exit 0
fi
if [[ "$cmd" == "release" && "$sub" == "upload" ]]; then
  exit 0
fi
if [[ "$cmd" == "repo" && "$sub" == "clone" ]]; then
  dest="$4"
  git clone "{self.tap_remote}" "$dest" >/dev/null 2>&1
  exit 0
fi
echo "unexpected gh invocation: $*" >&2
exit 1
""",
            encoding="utf-8",
        )
        gh_path.chmod(0o755)

    def _run_promote(self, *args: str) -> subprocess.CompletedProcess[str]:
        env = {
            k: v
            for k, v in os.environ.items()
            if k not in ("GH_TOKEN", "SOURCE_GH_TOKEN", "TAP_GH_TOKEN")
        }
        env["PATH"] = f"{self.fake_bin}:{env['PATH']}"
        env["TRIPLE"] = TRIPLE
        return subprocess.run(
            ["/bin/bash", str(SCRIPT), VERSION, *args],
            cwd=ROOT,
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )

    def test_dry_run_verifies_checksum_and_lists_both_upload_files(self) -> None:
        result = self._run_promote("--dry-run")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"would upload {ASSET_NAME}", result.stdout)
        self.assertIn(f"would upload {SHASUMS_NAME}", result.stdout)
        log = self.gh_log.read_text(encoding="utf-8")
        self.assertNotIn("release upload", log)

    def test_promote_uploads_tarball_and_shasums_and_updates_readme(self) -> None:
        result = self._run_promote()
        self.assertEqual(result.returncode, 0, result.stderr)

        upload_lines = [
            line
            for line in self.gh_log.read_text(encoding="utf-8").splitlines()
            if line.startswith("release upload ")
        ]
        self.assertEqual(len(upload_lines), 1)
        self.assertIn(f"/{ASSET_NAME} ", upload_lines[0])
        self.assertIn(f"/{SHASUMS_NAME} ", upload_lines[0])
        self.assertIn("--repo kckylechen1/homebrew-tachi", upload_lines[0])

        readme = subprocess.run(
            ["git", "--git-dir", str(self.tap_remote), "show", "main:README.md"],
            check=True,
            capture_output=True,
            text=True,
        ).stdout
        self.assertIn("shasum -a 256 -c tachi-vX.Y.Z-SHASUMS256.txt", readme)
        self.assertIn("shasum -a 256 -c --ignore-missing tachi-vX.Y.Z-bottles-SHASUMS256.txt", readme)
        self.assertIn("gh attestation verify", readme)
        self.assertIn("--repo kckylechen1/Tachi", readme)

    def test_promote_refuses_checksum_mismatch_before_upload(self) -> None:
        self.shasums.write_text(f"{'0' * 64}  {ASSET_NAME}\n", encoding="utf-8")
        result = self._run_promote()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("sha256 mismatch", result.stderr)
        log = self.gh_log.read_text(encoding="utf-8")
        self.assertNotIn("release upload", log)


if __name__ == "__main__":
    unittest.main()
