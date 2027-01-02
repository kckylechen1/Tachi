#!/usr/bin/env python3
"""Production `verify_pr` adapter entrypoint for Tachi remote A2A gateway (#2428).

Runs inside the gateway's confined worker sandbox against a detached worktree
at the admitted PR head commit. Verifies:
  1. Required `TACHI_REMOTE_*` contract variables are present and well-formed.
  2. The detached worktree's `git rev-parse HEAD` equals `TACHI_REMOTE_HEAD_SHA`.
  3. GitHub's authoritative check-runs API for that exact 40-hex commit reports
     a completed check run matching `TACHI_VERIFY_REQUIRED_CHECK` (default:
     `acceptance`).
  4. Optional operator local check command (`TACHI_VERIFY_LOCAL_CMD` as a JSON
     argv list) exits 0 when configured.

Emits one closed JSON receipt on stdout matching `validate_verify_pr_receipt`:
  {"status": "completed"|"failed", "repository": ..., "pull_request": ...,
   "head_sha": ..., "receipt_url": "https://github.com/..."}
"""

from __future__ import annotations

import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.parse
import urllib.request
from typing import Any

HEX_40_RE = re.compile(r"^[0-9a-f]{40}$")
REPO_RE = re.compile(r"^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$")
NUMERIC_ID_RE = re.compile(r"^[1-9][0-9]{0,23}$")
MAX_RESPONSE_BYTES = 1_048_576
DEFAULT_GITHUB_API_BASE = "https://api.github.com"
DEFAULT_REQUIRED_CHECK = "acceptance"


def fail(message: str) -> None:
    print(f"tachi_verify_pr: {message}", file=sys.stderr)
    raise SystemExit(1)


def is_valid_receipt_url(url: str, repository: str, pull_request: int) -> bool:
    if not url or len(url) > 512 or any(ch.isspace() for ch in url):
        return False
    parsed = urllib.parse.urlsplit(url)
    if parsed.scheme != "https" or parsed.netloc != "github.com":
        return False
    checks_path = f"/{repository}/pull/{pull_request}/checks"
    if (
        parsed.path == checks_path
        and not parsed.fragment
        and parsed.query.startswith("check_run_id=")
        and NUMERIC_ID_RE.match(parsed.query[len("check_run_id=") :])
    ):
        return True
    actions_prefix = f"/{repository}/actions/runs/"
    if parsed.path.startswith(actions_prefix) and not parsed.query and not parsed.fragment:
        rest = parsed.path[len(actions_prefix) :]
        if "/job/" in rest:
            run_id, job_id = rest.split("/job/", 1)
            return bool(NUMERIC_ID_RE.match(run_id) and NUMERIC_ID_RE.match(job_id))
    return False


def verify_local_git_head(expected_sha: str) -> None:
    proc = subprocess.run(
        ["git", "rev-parse", "--verify", "HEAD^{commit}"],
        capture_output=True,
        text=True,
        timeout=15,
    )
    if proc.returncode != 0:
        fail("git rev-parse HEAD failed")
    actual_sha = proc.stdout.strip().lower()
    if actual_sha != expected_sha:
        fail(f"worktree HEAD {actual_sha} does not match expected {expected_sha}")


def run_optional_local_cmd() -> bool:
    raw = os.environ.get("TACHI_VERIFY_LOCAL_CMD", "").strip()
    if not raw:
        return True
    try:
        argv = json.loads(raw)
    except json.JSONDecodeError:
        fail("TACHI_VERIFY_LOCAL_CMD must be a JSON string array")
    if (
        not isinstance(argv, list)
        or not argv
        or not all(isinstance(arg, str) and arg for arg in argv)
    ):
        fail("TACHI_VERIFY_LOCAL_CMD must be a non-empty JSON string array")
    proc = subprocess.run(argv, stdout=sys.stderr, stderr=sys.stderr)
    return proc.returncode == 0


def fetch_check_runs(api_base: str, repository: str, head_sha: str) -> list[dict[str, Any]]:
    base = api_base.rstrip("/")
    parsed_base = urllib.parse.urlsplit(base)
    if parsed_base.scheme not in ("https", "http"):
        fail("unsupported GitHub API scheme")
    if parsed_base.scheme == "http" and parsed_base.hostname not in ("127.0.0.1", "localhost"):
        fail("insecure http GitHub API base is only permitted on loopback for tests")
    url = f"{base}/repos/{repository}/commits/{head_sha}/check-runs?per_page=100"
    headers = {
        "Accept": "application/vnd.github+json",
        "User-Agent": "tachi-verify-pr/1",
        "X-GitHub-Api-Version": "2022-11-28",
    }
    token = os.environ.get("TACHI_VERIFY_GITHUB_TOKEN", "").strip()
    if token:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(url, headers=headers, method="GET")
    try:
        with urllib.request.urlopen(req, timeout=15) as resp:
            if resp.status != 200:
                fail(f"GitHub check-runs API returned HTTP {resp.status}")
            body = resp.read(MAX_RESPONSE_BYTES + 1)
    except urllib.error.HTTPError as exc:
        fail(f"GitHub check-runs API HTTP error {exc.code}")
    except urllib.error.URLError as exc:
        fail(f"GitHub check-runs API unreachable: {exc.reason}")
    if len(body) > MAX_RESPONSE_BYTES:
        fail("GitHub check-runs API response exceeded 1 MiB limit")
    try:
        payload = json.loads(body.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        fail("malformed JSON from GitHub check-runs API")
    runs = payload.get("check_runs")
    if not isinstance(runs, list):
        fail("missing check_runs array in GitHub API response")
    return [item for item in runs if isinstance(item, dict)]


def select_check_run(
    runs: list[dict[str, Any]],
    required_check: str,
    repository: str,
    pull_request: int,
    head_sha: str,
) -> tuple[str, str]:
    matching: list[dict[str, Any]] = []
    for run in runs:
        if run.get("name") != required_check:
            continue
        if str(run.get("head_sha", "")).lower() != head_sha:
            continue
        if run.get("status") != "completed":
            continue
        matching.append(run)
    if not matching:
        fail(f"no completed check run named {required_check!r} found for {head_sha}")
    # Prefer the most recent check run by numeric id.
    matching.sort(key=lambda item: int(item.get("id") or 0), reverse=True)
    chosen = matching[0]
    run_id = chosen.get("id")
    html_url = str(chosen.get("html_url") or "").strip()
    if is_valid_receipt_url(html_url, repository, pull_request):
        receipt_url = html_url
    elif isinstance(run_id, int) and run_id > 0:
        receipt_url = f"https://github.com/{repository}/pull/{pull_request}/checks?check_run_id={run_id}"
    else:
        fail("matched check run lacks a verifiable receipt URL or numeric id")
    conclusion = str(chosen.get("conclusion") or "").strip().lower()
    status = "completed" if conclusion == "success" else "failed"
    return status, receipt_url


def main() -> int:
    job = os.environ.get("TACHI_REMOTE_JOB", "").strip()
    if job != "verify_pr":
        fail(f"expected TACHI_REMOTE_JOB=verify_pr, got {job!r}")
    repository = os.environ.get("TACHI_REMOTE_REPOSITORY", "").strip()
    if not REPO_RE.match(repository):
        fail(f"invalid TACHI_REMOTE_REPOSITORY: {repository!r}")
    head_sha = os.environ.get("TACHI_REMOTE_HEAD_SHA", "").strip().lower()
    if not HEX_40_RE.match(head_sha):
        fail(f"invalid TACHI_REMOTE_HEAD_SHA: {head_sha!r}")
    pr_raw = os.environ.get("TACHI_REMOTE_PULL_REQUEST", "").strip()
    if not NUMERIC_ID_RE.match(pr_raw):
        fail(f"invalid TACHI_REMOTE_PULL_REQUEST: {pr_raw!r}")
    pull_request = int(pr_raw)

    verify_local_git_head(head_sha)
    local_ok = run_optional_local_cmd()

    api_base = os.environ.get("TACHI_VERIFY_GITHUB_API_BASE", DEFAULT_GITHUB_API_BASE).strip()
    required_check = os.environ.get("TACHI_VERIFY_REQUIRED_CHECK", DEFAULT_REQUIRED_CHECK).strip()
    if not required_check:
        fail("TACHI_VERIFY_REQUIRED_CHECK must not be empty")

    runs = fetch_check_runs(api_base, repository, head_sha)
    gh_status, receipt_url = select_check_run(
        runs, required_check, repository, pull_request, head_sha
    )
    final_status = "completed" if (gh_status == "completed" and local_ok) else "failed"

    receipt = {
        "status": final_status,
        "repository": repository,
        "pull_request": pull_request,
        "head_sha": head_sha,
        "receipt_url": receipt_url,
    }
    print(json.dumps(receipt, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
