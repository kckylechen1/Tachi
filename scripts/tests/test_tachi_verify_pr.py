#!/usr/bin/env python3
"""Unit tests for scripts/tachi_verify_pr.py."""

from __future__ import annotations

import http.server
import json
import os
import pathlib
import subprocess
import sys
import tempfile
import threading
import unittest

SCRIPT = pathlib.Path(__file__).resolve().parents[1] / "tachi_verify_pr.py"


class _MockGitHubHandler(http.server.BaseHTTPRequestHandler):
    responses: dict[str, tuple[int, dict]] = {}

    def do_GET(self) -> None:
        status, payload = self.responses.get(self.path, (404, {"message": "not found"}))
        body = json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, format: str, *args: object) -> None:
        return


def _init_git_repo(repo_dir: pathlib.Path) -> str:
    env = {
        **os.environ,
        "GIT_AUTHOR_NAME": "Tachi Test",
        "GIT_AUTHOR_EMAIL": "test@example.com",
        "GIT_COMMITTER_NAME": "Tachi Test",
        "GIT_COMMITTER_EMAIL": "test@example.com",
    }
    subprocess.run(["git", "init", "-q"], cwd=repo_dir, check=True, env=env)
    (repo_dir / "README.md").write_text("hello\n", encoding="utf-8")
    subprocess.run(["git", "add", "README.md"], cwd=repo_dir, check=True, env=env)
    subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=repo_dir, check=True, env=env)
    return subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo_dir, text=True).strip()


class TestTachiVerifyPr(unittest.TestCase):
    def setUp(self) -> None:
        self.tmpdir = tempfile.TemporaryDirectory()
        self.repo = pathlib.Path(self.tmpdir.name) / "repo"
        self.repo.mkdir()
        self.head_sha = _init_git_repo(self.repo)
        _MockGitHubHandler.responses = {}
        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _MockGitHubHandler)
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def tearDown(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        self.tmpdir.cleanup()

    def _run(self, extra_env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "TACHI_REMOTE_JOB": "verify_pr",
            "TACHI_REMOTE_REPOSITORY": "owner/repo",
            "TACHI_REMOTE_PULL_REQUEST": "42",
            "TACHI_REMOTE_HEAD_SHA": self.head_sha,
            "TACHI_VERIFY_GITHUB_API_BASE": f"http://127.0.0.1:{self.port}",
        }
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            [sys.executable, str(SCRIPT)],
            cwd=self.repo,
            env=env,
            capture_output=True,
            text=True,
        )

    def test_exact_head_green_actions_check_emits_completed_receipt(self) -> None:
        path = f"/repos/owner/repo/commits/{self.head_sha}/check-runs?per_page=100"
        _MockGitHubHandler.responses[path] = (
            200,
            {
                "check_runs": [
                    {
                        "id": 164661195939,
                        "name": "acceptance",
                        "head_sha": self.head_sha,
                        "status": "completed",
                        "conclusion": "success",
                        "html_url": "https://github.com/owner/repo/actions/runs/53171298860/job/164661195939",
                    }
                ]
            },
        )
        proc = self._run()
        self.assertEqual(proc.returncode, 0, proc.stderr)
        receipt = json.loads(proc.stdout)
        self.assertEqual(receipt["status"], "completed")
        self.assertEqual(receipt["repository"], "owner/repo")
        self.assertEqual(receipt["pull_request"], 42)
        self.assertEqual(receipt["head_sha"], self.head_sha)
        self.assertEqual(
            receipt["receipt_url"],
            "https://github.com/owner/repo/actions/runs/53171298860/job/164661195939",
        )

    def test_completed_failed_check_emits_failed_receipt(self) -> None:
        path = f"/repos/owner/repo/commits/{self.head_sha}/check-runs?per_page=100"
        _MockGitHubHandler.responses[path] = (
            200,
            {
                "check_runs": [
                    {
                        "id": 987654,
                        "name": "acceptance",
                        "head_sha": self.head_sha,
                        "status": "completed",
                        "conclusion": "failure",
                        "html_url": "https://github.com/owner/repo/runs/987654",
                    }
                ]
            },
        )
        proc = self._run()
        self.assertEqual(proc.returncode, 0, proc.stderr)
        receipt = json.loads(proc.stdout)
        self.assertEqual(receipt["status"], "failed")
        self.assertEqual(
            receipt["receipt_url"],
            "https://github.com/owner/repo/pull/42/checks?check_run_id=987654",
        )

    def test_mismatched_check_head_or_missing_check_refuses(self) -> None:
        path = f"/repos/owner/repo/commits/{self.head_sha}/check-runs?per_page=100"
        other_sha = "b" * 40 if self.head_sha != "b" * 40 else "c" * 40
        _MockGitHubHandler.responses[path] = (
            200,
            {
                "check_runs": [
                    {
                        "id": 111,
                        "name": "acceptance",
                        "head_sha": other_sha,
                        "status": "completed",
                        "conclusion": "success",
                    },
                    {
                        "id": 222,
                        "name": "acceptance",
                        "head_sha": self.head_sha,
                        "status": "in_progress",
                        "conclusion": None,
                    },
                ]
            },
        )
        proc = self._run()
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("no completed check run", proc.stderr)

    def test_worktree_head_mismatch_refuses(self) -> None:
        wrong_sha = "0" * 40 if self.head_sha != "0" * 40 else "1" * 40
        proc = self._run({"TACHI_REMOTE_HEAD_SHA": wrong_sha})
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("does not match expected", proc.stderr)


if __name__ == "__main__":
    unittest.main()
