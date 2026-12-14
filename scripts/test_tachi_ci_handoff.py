"""Exercise the handoff CLI across process restarts with offline GitHub responses."""
import json
import os
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

CLI = Path(__file__).resolve().with_name("tachi_ci_handoff.py")
REPO = "kckylechen1/Tachi"
BASE, HEAD, NEXT = "a" * 40, "b" * 40, "c" * 40
FAKE_GH = """
import json
from pathlib import Path
import sys
from urllib.parse import parse_qsl, urlsplit

root = Path(__file__).parent
args = sys.argv[1:]
with (root / 'calls').open('a') as log:
    print(json.dumps(args), file=log)
assert args.pop(0) == 'api'
while len(args) > 1:
    flag = args.pop(0)
    if flag in ('-X', '--method'):
        assert args.pop(0) == 'GET'
    elif flag == '--hostname':
        assert args.pop(0) == 'github.com'
    elif flag == '--allow-escape-sequences':
        assert args[-1].endswith('/logs')
    elif flag in ('-H', '--header'):
        args.pop(0)
    else:
        raise AssertionError(flag)
url = urlsplit(args[0])
query, data = json.loads((root / 'responses').read_text())[url.path.lstrip('/')]
assert sorted(parse_qsl(url.query)) == sorted(query.items())
if data is None:
    sys.exit('connection reset by peer')
if url.path.endswith('/logs'):
    print('2026-12-01T01:00:00.000Z', json.dumps(data))
else:
    print(json.dumps(data))
"""


class HandoffTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        gh = self.root / "gh"
        gh.write_text(f"#!{sys.executable}\n{FAKE_GH}")
        gh.chmod(0o755)
        self.calls = self.root / "calls"
        self.calls.touch()
        self.github()

    def github(self, head=HEAD, *, attempt=1, pending=False, offline=False,
               merged=False, dependency_merged=False):
        repo = dict(id=9, full_name=REPO)

        def pull(number, sha, done):
            return dict(number=number, id=700 + number,
                        head=dict(ref=f"topic-{number}", sha=sha, repo=repo),
                        base=dict(ref="main", sha=BASE, repo=repo),
                        draft=False, state="closed" if done else "open",
                        merged=done, mergeable=True, mergeable_state="clean",
                        auto_merge=None, merge_commit_sha="d" * 40)

        pr = pull(7, head, merged)
        run_id = 101 if head == HEAD else 102
        result = dict(status="in_progress" if pending else "completed",
                      conclusion=None if pending else "success", head_sha=head,
                      run_attempt=attempt)
        run = dict(id=run_id, run_number=run_id, check_suite_id=run_id + 10, head_branch=pr["head"]["ref"],
                   event="pull_request", path=".github/workflows/ci.yml",
                   repository=repo, head_repository=repo, pull_requests=[pr], **result)
        job = dict(id=run_id * 10 + attempt, run_id=run_id, name="acceptance", **result)
        prefix = f"repos/{REPO}"
        responses = {
            f"{prefix}/git/ref/heads/main": ({}, dict(ref="refs/heads/main", object=dict(type="commit", sha=BASE))),
            f"{prefix}/compare/{BASE}...{NEXT}": (
                dict(per_page="1"), dict(status="ahead", base_commit=dict(sha=BASE), merge_base_commit=dict(sha=BASE))),
            f"{prefix}/compare/{NEXT}...{BASE}": (
                dict(per_page="1"), dict(status="diverged", base_commit=dict(sha=NEXT),
                                         merge_base_commit=dict(sha="f" * 40))),
            f"{prefix}/pulls/7": ({}, pr),
            f"{prefix}/pulls/6": ({}, pull(6, "e" * 40, dependency_merged)),
            f"{prefix}/actions/workflows/ci.yml/runs": (
                dict(head_sha=head, event="pull_request", per_page="100"),
                dict(total_count=1, workflow_runs=[run])),
            f"{prefix}/actions/runs/{run_id}/attempts/{attempt}/jobs": (
                dict(per_page="100"), None if offline else dict(total_count=1, jobs=[job])),
            f"{prefix}/actions/jobs/{job['id']}/logs": (
                {}, dict(schema_version=1, scope="source_identity_only", acceptance_granted=False,
                         requested_head=head, base=BASE, checkout_sha="d" * 40, checkout_tree="e" * 40)),
        }
        (self.root / "responses").write_text(json.dumps(responses))

    def change(self, suffix, **data):
        path = self.root / "responses"
        responses = json.loads(path.read_text())
        responses[f"repos/{REPO}/{suffix}"][1].update(data)
        path.write_text(json.dumps(responses))

    def options(self, number=7):
        options = ["--state", str(self.root / "state"), "--repo", REPO]
        if number is not None:
            options.extend(["--pr", str(number)])
        return options

    def cli(self, *args, fail=False, stdin=None, number=7):
        cmd = [sys.executable, str(CLI), *self.options(number), *args]
        proc = subprocess.run(cmd, input=stdin, env=dict(os.environ, PATH=str(self.root)),
                              text=True, capture_output=True, timeout=10)
        self.assertEqual(proc.returncode != 0, fail, (cmd, proc.stdout, proc.stderr))
        if not fail:
            if number is None:
                return [json.loads(line) for line in proc.stdout.splitlines()]
            return json.loads(proc.stdout)

    def test_notification_before_submit(self):
        self.cli("notify", "ci", "--receipt", "early", "--head", HEAD,
                 "--run", "101", "--attempt", "1", fail=True)
        self.assertEqual(self.calls.read_text(), "")

    def test_late_events_cannot_restore_old_review(self):
        self.cli("submit", "--head", HEAD)
        self.assertEqual(self.cli("reconcile")["decision"], "needs_review")
        review = self.cli("review", "--head", HEAD, "--base", BASE)
        self.assertEqual(review["decision"], "needs_authorization")

        self.github(NEXT)
        current = self.cli("notify", "ci", "--receipt", "green", "--head", NEXT,
                           "--run", "102", "--attempt", "1")
        self.assertEqual(current["decision"], "needs_rereview")
        self.cli("notify", "pi", "--receipt", "push", "--head", NEXT,
                 "--previous-head", HEAD)
        late = self.cli("notify", "ci", "--receipt", "old", "--head", HEAD,
                        "--run", "101", "--attempt", "1")
        self.assertEqual(late["decision"], "needs_rereview")
        self.assertEqual(late["observed"]["head"], NEXT)
        self.assertEqual(late["observed"]["ci"]["run"], 102)
        self.assertEqual(late["matching_receipts"], dict(pi=["push"], ci=["green"]))
        self.cli("review", "--head", HEAD, "--base", BASE, fail=True)

    def test_replay_conflict_and_pending_rerun(self):
        self.cli("submit", "--head", HEAD)
        self.cli("reconcile")
        self.github(attempt=2, pending=True)
        event = ("notify", "ci", "--receipt", "rerun", "--head", HEAD,
                 "--run", "101", "--attempt")
        pending = self.cli(*event, "2")
        self.assertEqual(pending["decision"], "waiting_ci")
        self.assertEqual(pending["observed"]["ci"]["attempt"], 2)
        before = self.calls.read_text()
        self.cli(*event, "2")
        self.cli(*event, "3", fail=True)
        status = self.cli("status")
        self.assertEqual(self.calls.read_text(), before)
        self.assertEqual(status["receipt_counts"]["ci"], 1)
        self.assertEqual(status["decision"], "waiting_ci")

    def test_failed_job_read_survives_restart(self):
        self.cli("submit", "--head", HEAD)
        self.cli("reconcile")
        self.github(attempt=2, offline=True)
        self.cli("notify", "ci", "--receipt", "retry", "--head", HEAD,
                 "--run", "101", "--attempt", "2", fail=True)
        before = self.calls.read_text()
        state = self.cli("status")
        self.assertEqual(self.calls.read_text(), before)
        self.assertTrue(state["needs_reconcile"])
        self.assertEqual(state["receipt_counts"]["ci"], 1)
        self.github(attempt=2)
        recovered = self.cli("reconcile")
        self.assertFalse(recovered["needs_reconcile"])
        self.assertEqual(recovered["observed"]["ci"]["attempt"], 2)
        self.assertEqual(recovered["decision"], "needs_review")

    def test_rerunning_an_older_run_hides_a_later_green(self):
        self.cli("submit", "--head", HEAD)
        self.cli("review", "--head", HEAD, "--base", BASE)
        path = self.root / "responses"
        feed = json.loads(path.read_text())
        prefix = f"repos/{REPO}"
        runs = feed[f"{prefix}/actions/workflows/ci.yml/runs"][1]
        latest, = runs["workflow_runs"]
        older = dict(latest, id=100, run_number=100, run_attempt=2,
                     check_suite_id=110, status="in_progress", conclusion=None)
        runs.update(total_count=2, workflow_runs=[latest, older])
        path.write_text(json.dumps(feed))
        state = self.cli("notify", "ci", "--receipt", "reopened", "--run", "100",
                         "--head", HEAD, "--attempt", "2")
        self.assertEqual(state["decision"], "waiting_ci")
        self.assertEqual(state["observed"]["ci"]["run"], 100)
        older.update(status="completed", conclusion="failure")
        gate = dict(id=1002, run_id=100, run_attempt=2, name="acceptance", head_sha=HEAD,
                    status="completed", conclusion="failure")
        feed[f"{prefix}/actions/runs/100/attempts/2/jobs"] = [
            dict(per_page="100"), dict(total_count=1, jobs=[gate])]
        checks = [dict(gate, check_suite=dict(id=110), app=dict(id=15368))]
        feed[f"{prefix}/commits/{HEAD}/check-runs"] = [
            dict(check_name="acceptance", filter="latest", per_page="100"), dict(total_count=1, check_runs=checks)]
        path.write_text(json.dumps(feed))
        result = self.cli("reconcile")
        self.assertEqual(result["decision"], "needs_triage")
        self.assertEqual(result["observed"]["ci"]["job"], 1002)
        checks[0].update(check_suite=dict(id=111), id=1011, conclusion="success")
        path.write_text(json.dumps(feed))
        self.assertEqual(self.cli("reconcile")["decision"], "needs_authorization")
        checks[0].update(id=1010)
        path.write_text(json.dumps(feed))
        self.cli("reconcile", fail=True)
        self.assertTrue(self.cli("status")["needs_reconcile"])

    def test_dependency_then_merge(self):
        self.cli("submit", "--head", HEAD, "--after", "6")
        self.assertEqual(self.cli("reconcile")["decision"], "waiting_dependency")
        self.github(dependency_merged=True)
        self.assertEqual(self.cli("reconcile")["decision"], "needs_review")
        self.github(dependency_merged=True, merged=True)
        self.assertEqual(self.cli("reconcile")["decision"], "merged_observed")
        before = self.calls.read_text()
        self.assertEqual(self.cli("reconcile", number=None), [])
        self.assertEqual(self.calls.read_text(), before)

    def test_interrupted_refresh_records_receipt_before_io(self):
        self.cli("submit", "--head", HEAD)
        self.cli("review", "--head", HEAD, "--base", BASE)
        # Exit the test subprocess at the first GitHub call. No exception
        # handler can write a post-failure checkpoint on this path.
        interrupt = ("import os, tachi_ci_handoff as handoff; "
                     "handoff.github = lambda *args: os._exit(81); handoff.main()")
        event = ["notify", "pi", "--receipt", "pushed", "--previous-head", HEAD, "--head", NEXT]
        proc = subprocess.run([sys.executable, "-c", interrupt, *self.options(), *event],
                              cwd=CLI.parent, timeout=10)
        self.assertEqual(proc.returncode, 81)
        state = self.cli("status")
        self.assertEqual(state["decision"], "readback_required")
        self.assertNotIn("observed", state)
        self.assertEqual(state["receipt_counts"]["pi"], 1)
        self.github(NEXT)
        recovered, = self.cli("reconcile", number=None)
        self.assertEqual(recovered["decision"], "needs_rereview")
        self.assertEqual(self.cli(*event), recovered)

    def test_ci_was_green_before_main_moved(self):
        self.cli("submit", "--head", HEAD)
        self.cli("review", "--head", HEAD, "--base", BASE)
        # The PR and workflow still reference BASE. Only the Git ref has changed.
        self.change("git/ref/heads/main", object=dict(type="commit", sha=NEXT))
        state = self.cli("reconcile")
        self.assertEqual(state["decision"], "needs_revalidation")
        self.assertIsNone(state["review"])
        self.assertEqual(state["observed"]["base"], NEXT)
        self.assertEqual(state["observed"]["ci"]["base"], BASE)
        self.cli("review", "--head", HEAD, "--base", BASE, fail=True)
        revised = self.cli("review", "--head", HEAD, "--base", NEXT)
        self.assertEqual(revised["decision"], "needs_authorization")

    def test_gate_identity_and_observational_failure(self):
        path = self.root / "responses"
        feed = json.loads(path.read_text())
        runs = feed[f"repos/{REPO}/actions/workflows/ci.yml/runs"][1]
        runs["workflow_runs"][0]["conclusion"] = "failure"
        jobs = feed[f"repos/{REPO}/actions/runs/101/attempts/1/jobs"][1]
        gate, = jobs["jobs"]
        observer = dict(gate, id=3, name="Rust workspace (Linux, observational)", conclusion="failure")
        jobs["jobs"].append(observer)
        jobs["total_count"] = 2
        path.write_text(json.dumps(feed))
        self.assertEqual(self.cli("submit", "--head", HEAD)["decision"], "needs_review")
        gate["run_attempt"] = 2
        path.write_text(json.dumps(feed))
        self.cli("reconcile", fail=True)
        self.assertEqual(self.cli("status")["decision"], "readback_required")
        gate["run_attempt"] = 1
        gate["name"] = "another job"
        path.write_text(json.dumps(feed))
        self.assertEqual(self.cli("reconcile")["reason"], "missing_acceptance")

    def test_workflow_link_does_not_prove_the_tested_checkout(self):
        self.change("actions/jobs/1011/logs", base=NEXT)
        result = self.cli("submit", "--head", HEAD)
        self.assertEqual(result["decision"], "needs_revalidation")
        self.assertEqual(result["observed"]["ci"]["linked_base"], BASE)
        self.assertEqual(result["observed"]["ci"]["base"], NEXT)
        # A review of main cannot make a feature-only docs check cover
        # untested Rust introduced by retargeting the same PR to main.
        reviewed = self.cli("review", "--head", HEAD, "--base", BASE)
        self.assertEqual(reviewed["decision"], "needs_revalidation")
        self.assertEqual(reviewed["reason"], "ci_base_not_ancestor")
        self.change("actions/jobs/1011/logs", requested_head=NEXT)
        self.cli("reconcile", fail=True)
        self.assertTrue(self.cli("status")["needs_reconcile"])

    def test_job_cancellation_requires_positive_diagnostics(self):
        path = self.root / "responses"
        feed = json.loads(path.read_text())
        jobs = feed[f"repos/{REPO}/actions/runs/101/attempts/1/jobs"][1]
        gate, = jobs["jobs"]
        gate["conclusion"] = "failure"
        jobs["jobs"].append(dict(gate, id=12, name="Rust workspace", conclusion="cancelled"))
        jobs["total_count"] = 2
        self.cli("submit", "--head", HEAD)
        for message, expected in (
            ("The job was not acquired by Runner of type hosted even after multiple attempts", "runner_unavailable"),
            ("The job has exceeded the maximum execution time of 50m0s", "timeout"),
            ("The operation was canceled.", "acceptance_failed"),
        ):
            feed[f"repos/{REPO}/check-runs/12/annotations"] = [
                {"per_page": "100"}, [dict(annotation_level="failure", message=message)]]
            path.write_text(json.dumps(feed))
            state = self.cli("reconcile")
            self.assertEqual((state["decision"], state["reason"]), ("needs_triage", expected))

    def test_parallel_delivery_and_stream_replay(self):
        self.cli("submit", "--head", HEAD)
        with ThreadPoolExecutor(2) as pool:
            results = list(pool.map(lambda key: self.cli("notify", "github", stdin=key + "\n"),
                                    ["event-1", "event-2"]))
        self.assertEqual(sorted(r["receipt_counts"]["github"] for r in results), [1, 2])
        before = self.calls.read_text()
        self.cli("notify", "github", stdin="event-2\n")
        self.cli("notify", "github", stdin="x" * 129 + "\n", fail=True)
        self.assertEqual(self.calls.read_text(), before)

    def test_newer_failed_run_without_acceptance_blocks_older_green(self):
        self.cli("submit", "--head", HEAD)
        self.cli("review", "--head", HEAD, "--base", BASE)
        path = self.root / "responses"
        feed = json.loads(path.read_text())
        prefix = f"repos/{REPO}"
        runs = feed[f"{prefix}/actions/workflows/ci.yml/runs"][1]
        older, = runs["workflow_runs"]
        # Run 101 succeeded with `acceptance`, then a newer Run 102 failed before
        # creating an `acceptance` check-run. GitHub's latest `acceptance` check
        # still points to Run 101, which must not be promoted as green.
        newer = dict(older, id=102, run_number=102, check_suite_id=112,
                     status="completed", conclusion="failure")
        deleted_fork = dict(older, id=99, run_number=99, check_suite_id=109,
                            head_repository=None, pull_requests=[])
        runs.update(total_count=3, workflow_runs=[newer, older, deleted_fork])
        feed[f"{prefix}/actions/runs/102/attempts/1/jobs"] = [
            dict(per_page="100"),
            dict(total_count=1, jobs=[dict(id=1021, run_id=102, run_attempt=1, name="Rust workspace",
                                           head_sha=HEAD, status="completed", conclusion="failure")]),
        ]
        older_gate = dict(id=1011, run_id=101, run_attempt=1, name="acceptance", head_sha=HEAD,
                          status="completed", conclusion="success",
                          check_suite=dict(id=111), app=dict(id=15368))
        feed[f"{prefix}/commits/{HEAD}/check-runs"] = [
            dict(check_name="acceptance", filter="latest", per_page="100"),
            dict(total_count=1, check_runs=[older_gate]),
        ]
        path.write_text(json.dumps(feed))
        state = self.cli("reconcile")
        self.assertEqual((state["decision"], state["reason"]), ("needs_triage", "missing_acceptance"))
        self.assertEqual(state["observed"]["ci"]["run"], 102)

        # If a later rerun of an older run started after Run 102 and failed before
        # `acceptance`, run_started_at prevents Run 102's green from winning.
        older.update(run_attempt=2, conclusion="failure", run_started_at="2026-12-13T12:00:00Z")
        newer.update(conclusion="success", run_started_at="2026-12-13T11:00:00Z")
        feed[f"{prefix}/actions/runs/101/attempts/2/jobs"] = [
            dict(per_page="100"),
            dict(total_count=1, jobs=[dict(id=1012, run_id=101, run_attempt=2, name="Rust workspace",
                                           head_sha=HEAD, status="completed", conclusion="failure")]),
        ]
        newer_gate = dict(id=1022, run_id=102, run_attempt=1, name="acceptance", head_sha=HEAD,
                          status="completed", conclusion="success",
                          check_suite=dict(id=112), app=dict(id=15368))
        feed[f"{prefix}/commits/{HEAD}/check-runs"][1]["check_runs"] = [older_gate, newer_gate]
        feed[f"{prefix}/commits/{HEAD}/check-runs"][1]["total_count"] = 2
        path.write_text(json.dumps(feed))
        rerun = self.cli("reconcile")
        self.assertEqual((rerun["decision"], rerun["reason"]), ("needs_triage", "missing_acceptance"))
        self.assertEqual(rerun["observed"]["ci"]["run"], 101)
        self.assertEqual(rerun["observed"]["ci"]["attempt"], 2)

        # When both suites have completed acceptance checks and Run 102 is genuinely
        # newer, selecting by check ID avoids permanent ambiguity.
        older.update(run_started_at="2026-12-13T10:00:00Z")
        feed[f"{prefix}/actions/runs/102/attempts/1/jobs"][1]["jobs"] = [
            dict(id=1022, run_id=102, run_attempt=1, name="acceptance", head_sha=HEAD,
                 status="completed", conclusion="success")
        ]
        feed[f"{prefix}/actions/jobs/1022/logs"] = [
            {}, dict(schema_version=1, scope="source_identity_only", acceptance_granted=False,
                     requested_head=HEAD, base=BASE, checkout_sha="d" * 40, checkout_tree="e" * 40)
        ]
        path.write_text(json.dumps(feed))
        ok = self.cli("reconcile")
        self.assertEqual(ok["decision"], "needs_authorization")
        self.assertEqual(ok["observed"]["ci"]["job"], 1022)

    def test_mismatched_review_preserves_verified_readback_state(self):
        self.cli("submit", "--head", HEAD)
        self.assertEqual(self.cli("reconcile")["decision"], "needs_review")
        self.cli("review", "--head", NEXT, "--base", BASE, fail=True)
        status = self.cli("status")
        self.assertFalse(status["needs_reconcile"])
        self.assertEqual(status["decision"], "needs_review")
        self.assertIsNone(status["review"])


if __name__ == "__main__":
    unittest.main()
