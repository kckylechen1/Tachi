"""Unit tests for .githooks/pre-commit and scripts/install-git-hooks.sh.

All tests execute inside isolated temporary git repositories so live repository
git config and working trees are never modified.
"""

from __future__ import annotations

import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
PRE_COMMIT_SRC = ROOT / ".githooks" / "pre-commit"
INSTALLER_SRC = ROOT / "scripts" / "install-git-hooks.sh"
ALLOW_CHECK_SRC = ROOT / "scripts" / "check_clippy_allow_metadata.py"

CARGO_STUB = """#!/usr/bin/env bash
set -euo pipefail
printf 'cargo %s | CARGO_TARGET_DIR=%s\\n' "$*" "${CARGO_TARGET_DIR:-}" >> "${STUB_LOG:?}"
case "${1:-}" in
  fmt)
    if [[ "${STUB_FMT_FAIL:-0}" == "1" ]]; then
      printf 'Diff in src/lib.rs: unformatted code\\n' >&2
      exit 1
    fi
    exit 0
    ;;
  clippy)
    if [[ "${STUB_CLIPPY_FAIL:-0}" == "1" ]]; then
      printf 'error: clippy lint failure\\n' >&2
      exit 1
    fi
    exit 0
    ;;
  *)
    printf 'unexpected cargo invocation: %s\\n' "$*" >&2
    exit 2
    ;;
esac
"""

GITLEAKS_STUB = """#!/usr/bin/env bash
set -euo pipefail
printf 'gitleaks %s | CWD=%s\\n' "$*" "$(pwd -P)" >> "${STUB_LOG:?}"
if [[ "${STUB_GITLEAKS_FAIL:-0}" == "1" ]]; then
  printf 'leaks found: fake secret\\n' >&2
  exit 1
fi
exit 0
"""


def write_executable(path: Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    path.chmod(0o755)


class GitHooksTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp_path = Path(self._tmp.name)
        self.repo = self.tmp_path / "repo"
        self.stub_bin = self.tmp_path / "bin"
        self.log_file = self.tmp_path / "stub.log"
        self.cargo_home = self.tmp_path / "cargo-home"
        self.repo.mkdir()
        self.stub_bin.mkdir()
        self.cargo_home.mkdir()

        self._init_repo(self.repo)
        write_executable(self.stub_bin / "cargo", CARGO_STUB)
        # Ensure python3 resolves to the current test interpreter even with a minimal PATH.
        python_link = self.stub_bin / "python3"
        python_link.symlink_to(sys.executable)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _base_env(
        self,
        *,
        include_gitleaks: bool = False,
        extra: dict[str, str] | None = None,
    ) -> dict[str, str]:
        gitleaks_path = self.stub_bin / "gitleaks"
        if include_gitleaks:
            write_executable(gitleaks_path, GITLEAKS_STUB)
        elif gitleaks_path.exists():
            gitleaks_path.unlink()

        # Keep PATH deterministic so host gitleaks/cargo binaries do not interfere.
        git_dir = str(Path(shutil.which("git") or "/usr/bin/git").parent)
        bash_dir = str(Path(shutil.which("bash") or "/bin/bash").parent)
        path_parts = [str(self.stub_bin)]
        for directory in (git_dir, bash_dir, "/usr/bin", "/bin"):
            if directory not in path_parts:
                path_parts.append(directory)

        env = {
            "HOME": str(self.tmp_path / "home"),
            "PATH": os.pathsep.join(path_parts),
            "CARGO_HOME": str(self.cargo_home),
            "STUB_LOG": str(self.log_file),
            "GIT_AUTHOR_NAME": "Test User",
            "GIT_AUTHOR_EMAIL": "test@example.com",
            "GIT_COMMITTER_NAME": "Test User",
            "GIT_COMMITTER_EMAIL": "test@example.com",
        }
        if extra:
            env.update(extra)
        return env

    def _run(
        self,
        args: list[str],
        *,
        cwd: Path | None = None,
        env: dict[str, str] | None = None,
        check: bool = False,
    ) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            args,
            cwd=str(cwd or self.repo),
            env=env if env is not None else self._base_env(),
            text=True,
            capture_output=True,
            check=check,
        )

    def _init_repo(self, repo: Path) -> None:
        env = self._base_env()
        self._run(["git", "init"], cwd=repo, env=env, check=True)
        self._run(["git", "config", "user.name", "Test User"], cwd=repo, env=env, check=True)
        self._run(["git", "config", "user.email", "test@example.com"], cwd=repo, env=env, check=True)

        hook_dst = repo / ".githooks" / "pre-commit"
        hook_dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(PRE_COMMIT_SRC, hook_dst)

        installer_dst = repo / "scripts" / "install-git-hooks.sh"
        installer_dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(INSTALLER_SRC, installer_dst)

        allow_dst = repo / "scripts" / "check_clippy_allow_metadata.py"
        shutil.copy2(ALLOW_CHECK_SRC, allow_dst)

        (repo / "scripts" / "clippy_allow_item_baseline.json").write_text(
            json.dumps({"version": 2, "sites": {}}, indent=2) + "\n",
            encoding="utf-8",
        )
        (repo / "scripts" / "clippy_allow_crate_baseline.json").write_text(
            json.dumps({"version": 1, "crates": {}}, indent=2) + "\n",
            encoding="utf-8",
        )
        (repo / ".gitleaksignore").write_text("", encoding="utf-8")
        (repo / "README.md").write_text("# temp repo\n", encoding="utf-8")

        self._run(["git", "add", "."], cwd=repo, env=env, check=True)
        self._run(["git", "commit", "-m", "initial"], cwd=repo, env=env, check=True)

    def _install_hooks(self, cwd: Path | None = None) -> subprocess.CompletedProcess[str]:
        return self._run(["bash", str((cwd or self.repo) / "scripts" / "install-git-hooks.sh")], cwd=cwd)

    def _read_log(self) -> str:
        if not self.log_file.exists():
            return ""
        return self.log_file.read_text(encoding="utf-8")

    def test_scripts_pass_bash_syntax_and_supply_chain_policy(self) -> None:
        forbidden = re.compile(
            r"(^|\s)(curl|wget)\s|cargo\s+(install|fetch)|rustup\s"
        )
        for script in (PRE_COMMIT_SRC, INSTALLER_SRC):
            self.assertTrue(os.access(script, os.X_OK), f"{script} must be executable")
            res = subprocess.run(["bash", "-n", str(script)], text=True, capture_output=True)
            self.assertEqual(res.returncode, 0, f"bash -n failed for {script}: {res.stderr}")
            text = script.read_text(encoding="utf-8")
            self.assertIsNone(forbidden.search(text), f"forbidden bootstrapping command in {script}")

    def test_installer_sets_hooks_path_idempotently(self) -> None:
        first = self._install_hooks()
        self.assertEqual(first.returncode, 0, first.stderr)
        second = self._install_hooks()
        self.assertEqual(second.returncode, 0, second.stderr)

        cfg = self._run(["git", "config", "--get", "core.hooksPath"], check=True)
        self.assertEqual(cfg.stdout.strip(), ".githooks")

    def test_installer_rejects_non_executable_pre_commit(self) -> None:
        hook = self.repo / ".githooks" / "pre-commit"
        hook.chmod(stat.S_IRUSR | stat.S_IWUSR)

        res = self._install_hooks()
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("not executable", res.stderr)

    def test_installer_and_hook_work_in_git_worktree(self) -> None:
        worktree = self.tmp_path / "wt"
        self._run(["git", "worktree", "add", "-b", "wt-branch", str(worktree)], check=True)

        res = self._install_hooks(cwd=worktree)
        self.assertEqual(res.returncode, 0, res.stderr)

        cfg = self._run(["git", "config", "--get", "core.hooksPath"], cwd=worktree, check=True)
        self.assertEqual(cfg.stdout.strip(), ".githooks")

        (worktree / "docs.md").write_text("worktree docs\n", encoding="utf-8")
        self._run(["git", "add", "docs.md"], cwd=worktree, check=True)
        commit = self._run(
            ["git", "commit", "-m", "docs in worktree"],
            cwd=worktree,
            env=self._base_env(include_gitleaks=True),
        )
        self.assertEqual(commit.returncode, 0, commit.stderr)
        log = self._read_log()
        self.assertIn("gitleaks protect --staged --redact", log)
        self.assertIn(str(worktree.resolve()), log)
        self.assertNotIn("cargo ", log)

    def test_docs_only_commit_skips_rust_checks(self) -> None:
        self.assertEqual(self._install_hooks().returncode, 0)
        (self.repo / "NOTES.md").write_text("docs change\n", encoding="utf-8")
        self._run(["git", "add", "NOTES.md"], check=True)

        commit = self._run(
            ["git", "commit", "-m", "docs only"],
            env=self._base_env(include_gitleaks=False),
        )
        self.assertEqual(commit.returncode, 0, commit.stderr)
        self.assertIn("gitleaks not found in PATH", commit.stderr)
        self.assertEqual(self._read_log(), "")

    def test_unformatted_rust_file_blocks_commit(self) -> None:
        self.assertEqual(self._install_hooks().returncode, 0)
        src = self.repo / "src" / "lib.rs"
        src.parent.mkdir(parents=True, exist_ok=True)
        src.write_text("pub fn ok() {}\n", encoding="utf-8")
        self._run(["git", "add", "src/lib.rs"], check=True)

        commit = self._run(
            ["git", "commit", "-m", "bad fmt"],
            env=self._base_env(extra={"STUB_FMT_FAIL": "1"}),
        )
        self.assertNotEqual(commit.returncode, 0)
        self.assertIn("rustfmt check failed", commit.stderr)
        log = self._read_log()
        self.assertIn("cargo fmt --all --check", log)
        self.assertNotIn("cargo clippy", log)

    def test_unannotated_clippy_allow_blocks_commit(self) -> None:
        self.assertEqual(self._install_hooks().returncode, 0)
        src = self.repo / "src" / "lib.rs"
        src.parent.mkdir(parents=True, exist_ok=True)
        src.write_text(
            "#[allow(clippy::too_many_arguments)]\npub fn bad() {}\n",
            encoding="utf-8",
        )
        self._run(["git", "add", "src/lib.rs"], check=True)

        commit = self._run(["git", "commit", "-m", "unannotated allow"])
        self.assertNotEqual(commit.returncode, 0)
        self.assertIn("NEW clippy allow without metadata", commit.stderr)
        self.assertIn("Clippy allow metadata check failed", commit.stderr)
        self.assertNotIn("cargo clippy", self._read_log())

    def test_clippy_baseline_json_runs_fmt_and_metadata_without_clippy(self) -> None:
        self.assertEqual(self._install_hooks().returncode, 0)
        baseline = self.repo / "scripts" / "clippy_allow_item_baseline.json"
        baseline.write_text(
            json.dumps({"version": 2, "sites": {}}, indent=2) + "\n\n",
            encoding="utf-8",
        )
        self._run(["git", "add", "scripts/clippy_allow_item_baseline.json"], check=True)

        commit = self._run(["git", "commit", "-m", "update baseline"])
        self.assertEqual(commit.returncode, 0, commit.stderr)
        log = self._read_log()
        self.assertIn("cargo fmt --all --check", log)
        self.assertNotIn("cargo clippy", log)

    def test_cargo_toml_runs_clippy_respecting_cargo_target_dir(self) -> None:
        self.assertEqual(self._install_hooks().returncode, 0)
        (self.repo / "Cargo.toml").write_text("[workspace]\n", encoding="utf-8")
        self._run(["git", "add", "Cargo.toml"], check=True)

        custom_target = str(self.tmp_path / "custom-target")
        commit = self._run(
            ["git", "commit", "-m", "manifest change"],
            env=self._base_env(extra={"CARGO_TARGET_DIR": custom_target}),
        )
        self.assertEqual(commit.returncode, 0, commit.stderr)
        log = self._read_log()
        self.assertNotIn("cargo fmt", log)
        self.assertIn(
            f"cargo clippy --workspace --all-targets --locked --target-dir {custom_target} -- -D warnings"
            f" | CARGO_TARGET_DIR={custom_target}",
            log,
        )

    def test_clean_rust_commit_runs_all_checks_and_blocks_on_clippy_failure(self) -> None:
        self.assertEqual(self._install_hooks().returncode, 0)
        src = self.repo / "src" / "lib.rs"
        src.parent.mkdir(parents=True, exist_ok=True)
        src.write_text(
            "#[allow(clippy::too_many_arguments)] // reason=test; expires=2027-01-01; owner=tester\n"
            "pub fn ok() {}\n",
            encoding="utf-8",
        )
        self._run(["git", "add", "src/lib.rs"], check=True)

        failed = self._run(
            ["git", "commit", "-m", "clippy fails"],
            env=self._base_env(extra={"STUB_CLIPPY_FAIL": "1", "CARGO_TARGET_DIR": "rel-target"}),
        )
        self.assertNotEqual(failed.returncode, 0)
        self.assertIn("cargo clippy failed", failed.stderr)
        expected_target = f"{self.repo.resolve()}/rel-target"
        self.assertIn(f"--target-dir {expected_target}", self._read_log())

        self.log_file.unlink()
        passed = self._run(
            ["git", "commit", "-m", "clean rust commit"],
            env=self._base_env(include_gitleaks=True, extra={"CARGO_TARGET_DIR": expected_target}),
        )
        self.assertEqual(passed.returncode, 0, passed.stderr)
        log = self._read_log()
        self.assertIn("gitleaks protect --staged --redact", log)
        self.assertIn("cargo fmt --all --check", log)
        self.assertIn(
            f"cargo clippy --workspace --all-targets --locked --target-dir {expected_target} -- -D warnings",
            log,
        )

    def test_gitleaks_failure_blocks_commit(self) -> None:
        self.assertEqual(self._install_hooks().returncode, 0)
        (self.repo / "secret.txt").write_text("API_KEY=fake\n", encoding="utf-8")
        self._run(["git", "add", "secret.txt"], check=True)

        commit = self._run(
            ["git", "commit", "-m", "secret"],
            env=self._base_env(include_gitleaks=True, extra={"STUB_GITLEAKS_FAIL": "1"}),
        )
        self.assertNotEqual(commit.returncode, 0)
        self.assertIn("gitleaks detected a potential secret", commit.stderr)
        self.assertIn("gitleaks protect --staged --redact", self._read_log())


if __name__ == "__main__":
    unittest.main()
