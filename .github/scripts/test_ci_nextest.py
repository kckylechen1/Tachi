"""Exercise real Git snapshots and shell commands with offline GitHub records."""
import os
from pathlib import Path
import subprocess
import tempfile
import textwrap
import unittest
from unittest.mock import patch

import ci_nextest as ci


ROOT = Path(__file__).resolve().parents[2]


class NextestReuse(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.base = Path(scratch.name)
        self.repo = self.base / "repo"
        self.repo.mkdir()
        for tool in ("rustc", "cargo", "nextest"):
            script = self.base / tool
            script.write_text("#!/bin/sh\necho v1\n")
            script.chmod(0o755)
        env = patch.dict(os.environ, {"PATH": f"{self.base}:{os.environ['PATH']}",
                                      "GIT_AUTHOR_NAME": "test", "GIT_COMMITTER_NAME": "test",
                                      "GIT_AUTHOR_EMAIL": "ci@example.org", "GIT_COMMITTER_EMAIL": "ci@example.org"})
        env.start()
        self.addCleanup(env.stop)
        self.git("init", "-q")
        base_tree = self.git("write-tree")
        base = self.git("commit-tree", base_tree, "-m", "base")
        (self.repo / "Cargo.lock").write_text("version = 4")
        self.git("add", "Cargo.lock")
        tree = self.git("write-tree")
        self.head = self.git("commit-tree", tree, "-p", base, "-m", "pr")
        merge = self.git("commit-tree", tree, "-p", base, "-p", self.head, "-m", "tested")
        self.landed = self.git("commit-tree", tree, "-p", base, "-m", "squashed")
        self.git("reset", "--hard", merge)
        self.env = dict(GITHUB_EVENT_NAME="pull_request", GITHUB_REPOSITORY="owner/app",
                        GITHUB_REPOSITORY_OWNER="owner", GITHUB_RUN_ATTEMPT="1", GITHUB_JOB="rust",
                        PR_NUMBER="42", PR_HEAD_SHA=self.head, PR_BASE_SHA=base, GITHUB_SHA=merge,
                        RUNNER_OS="macOS", RUNNER_ARCH="ARM64", ImageOS="macos15", ImageVersion="15.1",
                        CARGO_BUILD_JOBS="2", CARGO_PROFILE_DEV_DEBUG="0", CARGO_PROFILE_TEST_DEBUG="0",
                        CARGO_PROFILE_DEV_STRIP="none", CARGO_PROFILE_TEST_STRIP="none",
                        NEXTEST_TEST_THREADS="4", RUST_TEST_THREADS="4", AUDITED_NEXTEST=str(self.base / "nextest"))

    def git(self, *args):
        return ci.git(self.repo, "-c", "commit.gpgSign=false", *args).decode().strip()

    def record(self):
        key = ci.identify(self.repo, self.env)["key"]
        self.git("reset", "--hard", self.landed)
        self.env.update(GITHUB_EVENT_NAME="push", GITHUB_REF="refs/heads/main", GITHUB_SHA=self.landed)
        repo = {"full_name": "owner/app"}
        user = {"login": "owner"}
        success = dict(status="completed", conclusion="success")
        self.pr = dict(number=42, user=user, merged_at="2026-12-01", state="closed", merge_commit_sha=self.landed,
                       head=dict(sha=self.head, ref="test", repo=repo), base=dict(ref="main", repo=repo))
        run = dict(success, id=123, head_sha=self.head, run_attempt=2, event="pull_request",
                   path=".github/workflows/ci.yml", repository=repo, head_repository=repo,
                   actor=user, triggering_actor=user, head_branch="test", pull_requests=[])
        self.runs = dict(total_count=1, workflow_runs=[run])
        job = dict(success, run_id=123, run_attempt=2, head_sha=self.head)
        self.suite = dict(success, name="Run workspace tests", number=8)
        self.marker = dict(success, name=ci.MARKER + key, number=9)
        self.jobs = [dict(job, name="acceptance"),
                     dict(job, name=ci.JOBS["rust"], steps=[self.suite, self.marker])]

    def lookup(self, latest=None):
        responses = iter([[self.pr], self.runs, dict(total_count=len(self.jobs), jobs=self.jobs),
                          latest or self.runs])
        return ci.discover(self.env, lambda route: next(responses))

    def test_squash_reuses_only_matching_runner_and_tree(self):
        self.record()
        evidence = self.lookup()
        self.assertEqual(set(evidence), {"rust"})
        self.env.update(PR_EVIDENCE=evidence["rust"])
        self.assertEqual(ci.identify(self.repo, self.env), {"source": "123/attempts/2"})
        for change in [dict(ImageVersion="15.2"), dict(RUSTFLAGS="-Copt-level=2"),
                       dict(GITHUB_RUN_ATTEMPT="2"), dict(GITHUB_EVENT_NAME="workflow_dispatch"),
                       dict(PR_EVIDENCE=evidence["rust"].replace("42:", "43:", 1))]:
            with self.subTest(change=change):
                self.assertEqual(ci.identify(self.repo, self.env | change), {})
        (self.repo / "Cargo.lock").write_text("changed by concurrent merge")
        with self.assertRaises(ValueError):
            ci.identify(self.repo, self.env)
        self.git("add", "Cargo.lock")
        self.git("commit", "-m", "integrated")
        self.env["GITHUB_SHA"] = self.git("rev-parse", "HEAD")
        self.assertEqual(ci.identify(self.repo, self.env), {})

    def test_no_reuse_after_skips_or_supersession(self):
        self.record()
        for row in (self.suite, self.marker, self.jobs[1]):
            with patch.dict(row, conclusion="skipped"):
                self.assertEqual(self.lookup(), {})
        with patch.dict(self.jobs[0], conclusion="failure"), self.assertRaises(ValueError):
            self.lookup()
        with patch.dict(self.pr["head"], repo={"full_name": "fork/app"}), self.assertRaises(ValueError):
            self.lookup()
        other = dict(self.runs["workflow_runs"][0], run_attempt=3)
        with self.assertRaises(ValueError):
            self.lookup(dict(total_count=1, workflow_runs=[other]))
        with patch.dict(self.runs, total_count=2), self.assertRaises(ValueError):
            self.lookup()

    def test_lookup_failure_cannot_set_a_skip_output(self):
        self.record()
        output = self.base / "output"
        output.touch()
        env = self.env | {"GITHUB_OUTPUT": str(output)}
        with patch.dict(os.environ, env), patch("sys.argv", ["ci_nextest.py", "--discover"]):
            for problem in [subprocess.TimeoutExpired("gh", 10), b"invalid response"]:
                with patch.object(ci.subprocess, "check_output", side_effect=[problem]):
                    ci.main()
                self.assertEqual(output.read_text(), "")

    def test_accepted_run_with_a_failed_observer_keeps_only_proven_platforms(self):
        self.record()
        run = self.runs["workflow_runs"][0]
        run["conclusion"] = "failure"
        windows = dict(self.jobs[0], name="Physical DB identity fallback (Windows, tachi-clean)",
                       conclusion="failure")
        self.jobs.append(windows)
        # Live acceptance-plan.json has no in-workflow observational jobs, so a
        # failed Windows job is rejected unless the plan explicitly classifies it.
        with self.assertRaises(ValueError):
            self.lookup()
        with patch.object(ci, "classify_jobs", return_value=(["rust"], ["physical-db-identity-windows"])):
            self.assertEqual(set(self.lookup()), {"rust"})
            with patch.dict(windows, conclusion="cancelled"), self.assertRaises(ValueError):
                self.lookup()
            with patch.dict(self.jobs[0], conclusion="failure"), self.assertRaises(ValueError):
                self.lookup()
            with patch.dict(windows, name="Secret scan (gitleaks)"), self.assertRaises(ValueError):
                self.lookup()
            with patch.dict(windows, conclusion="success"), self.assertRaises(ValueError):
                self.lookup()
            with self.assertRaises(ValueError):
                self.lookup(dict(total_count=1, workflow_runs=[dict(run, conclusion="cancelled")]))
        # A display name alone cannot authorize an exclusion.
        with patch.object(ci, "classify_jobs", return_value=(["physical-db-identity-windows"], [])), self.assertRaises(ValueError):
            self.lookup()

    def test_real_steps_record_only_successful_workspace_runs(self):
        scripts = (ROOT / ".github/workflows/ci.yml").read_text().split("      - name: Run workspace tests\n")[1:]
        self.assertEqual(len(scripts), 1)
        selector = self.repo / ".github/scripts/ci_affected_crates.py"
        selector.parent.mkdir(parents=True)
        output = self.base / "output"
        for step in scripts:
            body = textwrap.dedent(step.split("        run: |\n", 1)[1].split("\n      - ", 1)[0])
            for args, result, receipt in [("-p\\nmemcore", 0, ""), ("--workspace", 1, ""),
                                          ("--workspace", 0, "full=true\n")]:
                selector.write_text(f'print("{args}")\n')
                Path(self.env["AUDITED_NEXTEST"]).write_text(f"#!/bin/sh\nexit {result}\n")
                output.write_text("")
                env = os.environ | self.env | {"GITHUB_OUTPUT": str(output)}
                proc = subprocess.run(["bash", "-e", "-c", body], env=env, cwd=self.repo, timeout=10)
                self.assertEqual((proc.returncode, output.read_text()), (result, receipt))


if __name__ == "__main__":
    unittest.main()
