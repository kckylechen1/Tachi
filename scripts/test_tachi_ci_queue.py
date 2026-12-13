"""Exercise the queue with the on-disk lock and receipt shapes used by Lander."""
import fcntl
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import tachi_ci_queue as queue


REPO = "example/quant"
HEAD = "a" * 40
BASE = "b" * 40
NEXT = "c" * 40


def row(pr, head=HEAD, *, final=True, draft=False, target="main"):
    # Deliberately unrelated comparison point. main comes from ls-remote.
    return f"{pr} {head} branch-{pr} {target} {str(draft).lower()} {str(final).lower()} {NEXT}"


def selected(view):
    return [(item["pr"], item["lane"]) for item in view["dispatch"]]


class QueueTest(unittest.TestCase):
    def setUp(self):
        home = tempfile.TemporaryDirectory()
        self.addCleanup(home.cleanup)
        self.home = Path(home.name)
        self.jobs = self.home / "accept-poller"
        self.receipts = self.home / "hv-receipts"
        self.jobs.mkdir()
        self.receipts.mkdir()

    def plan(self, *rows, now=100, base=BASE, slots=2):
        return queue.plan(self.home, queue.parse_snapshot(rows), REPO, base, slots, False, now)

    def lock(self, path, metadata=""):
        fd = path.open("w")
        self.addCleanup(fd.close)
        fcntl.flock(fd, fcntl.LOCK_EX)
        fd.write(metadata)
        fd.flush()
        return fd

    def receipt(self, pr, **fields):
        data = dict(head_sha=HEAD, base_sha=BASE, attempt="attempt.1234",
                    verify_head="d"*40, verify_tree="e"*40, exit="0", ci_result="pass",
                    review_result="not_required", ci_lane="full", merge_state="not_requested")
        data.update(fields)
        (self.receipts / f"{pr}-{HEAD[:9]}.rc").write_text(
            "".join(f"{k}={v}\n" for k, v in data.items()))

    def test_locked_final_outlives_ci_and_disappearing_pr(self):
        # The worker may have switched heads internally or merged while
        # cleaning up. An absent PR still consumes capacity until fd 7 closes.
        final = self.lock(self.jobs / "81.lock", HEAD + " final\n")
        rows = [row(4), row(3), row(6, final=False), row(5, final=False)]
        view = self.plan(*rows)
        self.assertEqual(selected(view), [(5, "verify")])
        self.assertEqual(view["active"][0]["status"], "not_open")
        self.assertEqual(selected(self.plan(*rows, slots=1)), [])
        final.close()
        self.assertEqual(selected(self.plan(*rows)), [(3, "final"), (5, "verify")])
        # A second final cannot start even when more CI slots are free.
        self.assertEqual(selected(self.plan(*rows, slots=4)), [(3, "final"), (5, "verify"), (6, "verify")])

    def test_unknown_worker_and_unavailable_slots(self):
        fd = self.lock(self.jobs / "1.lock")
        self.assertEqual(selected(self.plan(row(1), row(2), row(3, final=False))), [(3, "verify")])
        fd.close()
        self.lock(self.receipts / ".lock")
        self.lock(self.receipts / ".lock-ci-2")
        self.assertEqual(selected(self.plan(row(1), row(2, final=False))), [])

    def test_reconcile_replaces_old_head_and_keeps_age_over_base_change(self):
        queue.publish(self.jobs, self.plan(row(7), row(8), row(9), row(10)))
        self.receipt(8, merge_state="failed", reason="base_moved_or_unknown")
        new = HEAD[:9] + "f" * 31
        self.receipt(7, merge_state="review_blocked", review_result="not_clean")
        view = self.plan(row(7, new), row(6), row(8), row(9, draft=True), row(1, target="parent"),
                         base=NEXT, now=120)
        states = {i["pr"]: i["state"] for i in view["items"]}
        self.assertEqual(states, {1: "waiting_parent", 6: "pending", 7: "pending",
                                  8: "refresh_base", 9: "draft"})
        self.assertEqual(selected(view), [(8, "final")])
        self.assertEqual([(i["pr"], i["reason"]) for i in view["retired"]],
                         [(7, "replaced"), (10, "not_open")])

    def test_unconfirmed_merge_and_handoffs(self):
        self.receipt(2, merge_state="queued")
        self.receipt(3, merge_state="review_blocked", review_result="not_clean")
        self.receipt(4, exit="1", merge_state="ci_failed", ci_result="fail")
        self.receipt(5, exit="1", merge_state="infra_failed", ci_result="infra_error")
        self.receipt(6, exit="3", merge_state="env_retry", ci_result="infra_error")
        self.receipt(7)
        rows = [row(i) for i in range(1, 7)] + [row(7, final=False), row(8, final=False)]
        view = self.plan(*rows)
        self.assertEqual([i["state"] for i in view["items"]],
                         ["pending", "waiting_merge", "handoff_review", "handoff_code",
                          "handoff_infra", "retry_environment", "verified_only", "pending"])
        self.assertEqual(selected(view), [(8, "verify")])
        self.assertEqual(selected(self.plan(*(rows[:1] + rows[2:]))), [(1, "final"), (8, "verify")])

    def test_current_pass_can_resume_but_failed_attempt_cannot_starve_queue(self):
        self.receipt(8)
        queue.publish(self.jobs, self.plan(row(1), row(8)))
        view = self.plan(row(8), row(1), now=130)
        self.assertEqual(selected(view), [(8, "final")])
        self.receipt(8, merge_state="failed", reason="merge_request_failed", attempt="attempt.new")
        view = self.plan(row(8), row(1), now=140)
        self.assertEqual(selected(view), [(1, "final")])
        self.assertEqual(view["items"][1]["state"], "retry_merge")
        # A fast failure can arrive in the very same second as admission.
        self.receipt(1, merge_state="blocked", reason="live_pr_ineligible", attempt="attempt.new")
        self.assertEqual(selected(self.plan(row(1), row(2), now=100)), [(2, "final")])

    def test_hold_during_review_outage_does_not_block_other_work(self):
        self.receipt(2, merge_state="blocked", reason="review_unavailable")
        self.receipt(3, merge_state="blocked", reason="review_unavailable_exhausted")
        self.receipt(4, merge_state="failed", reason="merge_result_unconfirmed")
        view = self.plan(row(2, final=False), row(3), row(4), row(5, final=False), row(6), slots=1)
        self.assertEqual(selected(view), [(5, "verify")])
        self.assertEqual([i["state"] for i in view["items"][:3]],
                         ["verified_only", "handoff_review", "waiting_merge"])
        self.assertEqual(view["items"][1]["owner"], "author")

    def test_wake_reconciles_failures_without_spending_retries(self):
        self.receipt(1, exit="3", merge_state="env_retry", ci_result="infra_error")
        self.receipt(2, merge_state="blocked", reason="review_unavailable")
        self.receipt(3, merge_state="failed", reason="merge_request_failed")
        queue.publish(self.jobs, self.plan(row(1), row(2), row(3)))
        pulls = queue.parse_snapshot([row(1), row(2), row(3), row(4)])
        wake = queue.plan(self.home, pulls, REPO, BASE, 2, False, 120, wake=True)
        self.assertEqual([i["state"] for i in wake["items"]],
                         ["retry_environment", "retry_review", "retry_merge", "pending"])
        self.assertEqual(selected(wake), [(4, "final")])
        queue.publish(self.jobs, wake)
        self.assertEqual(selected(self.plan(row(1), row(2), row(3), row(4), now=130)), [(1, "final")])

    def test_ambiguous_receipt_is_isolated_and_does_not_prove_a_pass(self):
        self.receipt(1)
        with (self.receipts / f"1-{HEAD[:9]}.rc").open("a") as f:
            f.write("exit=1\n")
        view = self.plan(row(1), row(2))
        self.assertEqual(view["items"][0]["state"], "reconcile")
        self.assertEqual(selected(view), [(2, "final")])

    def test_preview_and_atomic_poll_recovery(self):
        path = self.jobs / "tachi-queue.json"
        def invoke(text, *, save=True):
            # Emulate the existing poller's file descriptor, including fd 8
            # shared with the child running the planner in isolated mode.
            args = ["sh", "-c", 'exec 8>"$HOME/accept-poller/lock"; exec "$@"', "sh",
                    sys.executable, "-I", queue.__file__, "--base", BASE, "--repo", REPO, "--slots", "2"]
            if save:
                args.append("--publish")
            return subprocess.run(args, input=text, env=dict(os.environ, HOME=str(self.home)),
                                  text=True, capture_output=True, timeout=10)

        preview = invoke(row(4), save=False)
        self.assertEqual(selected(json.loads(preview.stdout)), [(4, "final")])
        self.assertFalse(path.exists())
        published = invoke(row(4))
        self.assertEqual(published.stdout, f"4 {HEAD} final\n", published.stderr)
        before = path.read_bytes()
        lock = self.lock(self.jobs / "lock")
        blocked = invoke(row(5))
        self.assertNotEqual(blocked.returncode, 0)
        self.assertEqual(blocked.stdout, "")
        self.assertEqual(path.read_bytes(), before)
        lock.close()
        invalid = invoke(row(4) + "\n" + row(4, NEXT))
        self.assertNotEqual(invalid.returncode, 0)
        self.assertEqual(invalid.stdout, "")
        self.assertEqual(path.read_bytes(), before)
        self.assertEqual(invoke("").returncode, 0)
        self.assertEqual(json.loads(path.read_bytes())["retired"][0]["pr"], 4)


if __name__ == "__main__":
    unittest.main()
