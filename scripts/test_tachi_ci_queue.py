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

    def plan(self, *rows, now=100, base=BASE, slots=2, **options):
        return queue.plan(self.home, queue.parse_snapshot(rows), REPO, base, slots, False, now, **options)

    def invoke(self, text, *flags, save=True, slots=2):
        # Emulate the existing poller's file descriptor, including fd 8
        # shared with the child running the planner in isolated mode.
        args = ["sh", "-c", 'exec 8>"$HOME/accept-poller/lock"; exec "$@"', "sh",
                sys.executable, "-I", queue.__file__, "--base", BASE, "--repo", REPO,
                "--slots", str(slots), *flags]
        if save:
            args.append("--publish")
        return subprocess.run(args, input=text, env=dict(os.environ, HOME=str(self.home)),
                              text=True, capture_output=True, timeout=10)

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
        (self.receipts / f"{pr}-{data['head_sha'][:9]}.rc").write_text(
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
        preview = self.invoke(row(4), save=False)
        self.assertEqual(selected(json.loads(preview.stdout)), [(4, "final")])
        self.assertFalse(path.exists())
        published = self.invoke(row(4))
        self.assertEqual(published.stdout, f"4 {HEAD} final\n", published.stderr)
        before = path.read_bytes()
        lock = self.lock(self.jobs / "lock")
        blocked = self.invoke(row(5))
        self.assertNotEqual(blocked.returncode, 0)
        self.assertEqual(blocked.stdout, "")
        self.assertEqual(path.read_bytes(), before)
        lock.close()
        invalid = self.invoke(row(4) + "\n" + row(4, NEXT))
        self.assertNotEqual(invalid.returncode, 0)
        self.assertEqual(invalid.stdout, "")
        self.assertEqual(path.read_bytes(), before)
        self.assertEqual(self.invoke("").returncode, 0)
        self.assertEqual(json.loads(path.read_bytes())["retired"][0]["pr"], 4)

    def test_default_wire_and_opt_in_preview(self):
        text = "\n".join([row(1), row(2, NEXT), row(3, final=False)])
        path = self.jobs / "tachi-queue.json"
        result = self.invoke(text)
        self.assertEqual(result.stdout, f"1 {HEAD} final\n3 {HEAD} verify\n", result.stderr)
        view = json.loads(path.read_bytes())
        self.assertEqual(view["schema"], "tachi.ci.queue.v1")
        self.assertNotIn("train", view)
        self.assertEqual(selected(view), [(1, "final"), (3, "verify")])
        self.lock(self.jobs / "1.lock", f"{HEAD} final")
        self.assertEqual(self.invoke(text, slots=3).stdout, f"3 {HEAD} verify\n")
        before = path.read_bytes()
        preview = self.invoke(text, "--train-plan", slots=3, save=False)
        view = json.loads(preview.stdout)
        self.assertEqual(view["train"], dict(enabled=True, leader=dict(pr=1, head=HEAD),
                                              follower=dict(pr=2, head=NEXT)))
        self.assertEqual(path.read_bytes(), before)
        self.assertFalse((self.jobs / "tachi-train.claim").exists())
        result = self.invoke(text, "--train", slots=3)
        self.assertEqual(result.stdout, f"3 {HEAD} verify\n2 {NEXT} train 1 {HEAD}\n", result.stderr)
        self.assertEqual(self.invoke(text, "--train", slots=3).stdout, f"3 {HEAD} verify\n")

    def test_phase_b_requires_exact_reservation_and_only_emits_train(self):
        text = "\n".join([row(1), row(2, NEXT), row(3, final=False)])
        flags = ("--train-for", "1", HEAD)
        self.assertEqual(self.invoke(text, "--train").stdout, f"1 {HEAD} final\n3 {HEAD} verify\n")
        absent = self.invoke(text, *flags)
        self.assertEqual((absent.returncode, absent.stdout), (0, ""), absent.stderr)
        self.lock(self.jobs / "1.lock", f"{HEAD} final\n")
        for parent, head in [("2", HEAD), ("1", NEXT)]:
            result = self.invoke(text, "--train-for", parent, head, slots=4)
            self.assertEqual((result.returncode, result.stdout), (0, ""), result.stderr)
        # The unreserved verify still has priority, but Phase B cannot emit it.
        full = self.invoke(text, *flags)
        self.assertEqual((full.returncode, full.stdout), (0, ""), full.stderr)
        result = self.invoke(text, *flags, slots=3)
        self.assertEqual(result.stdout, f"2 {NEXT} train 1 {HEAD}\n", result.stderr)
        self.assertEqual(self.invoke(text, *flags, slots=3).stdout, "")

    def test_invalid_train_arguments_fail_before_publication(self):
        self.lock(self.jobs / "1.lock", f"{HEAD} final")
        for flags in [("--train-for", "0", HEAD), ("--train-for", "-1", HEAD),
                      ("--train-for", "x", HEAD), ("--train-for", "1", HEAD.upper()),
                      ("--train-for", "1", HEAD[:-1]), ("--train-for", "1"),
                      ("--train-f", "1", HEAD), ("--train-for", "0", HEAD, "--train-for", "1", HEAD),
                      ("--train", "--train-for", "1", HEAD), ("--train-plan",)]:
            with self.subTest(flags=flags):
                result = self.invoke(row(1) + "\n" + row(2), *flags)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, "")
                self.assertFalse((self.jobs / "tachi-queue.json").exists())

    def test_invalid_leader_and_conflicting_reservations(self):
        self.lock(self.jobs / "1.lock", f"{HEAD} final")
        for rows in [[], [row(1, NEXT)], [row(1, draft=True)], [row(1, target="parent")],
                     [row(1, final=False)]]:
            with self.subTest(rows=rows):
                self.assertEqual(selected(self.plan(*rows, row(2), train=True)), [])
        for path, claim in [(self.jobs / "3.lock", ""), (self.jobs / "3.lock", f"{HEAD} final"),
                            (self.receipts / ".lock-merge", "")]:
            with self.subTest(path=path, claim=claim), self.lock(path, claim):
                self.assertEqual(selected(self.plan(row(1), row(2), row(3), train=True, slots=4)), [])

    def test_unknown_claims_reserve_final(self):
        for claim in ["", f"{HEAD} verify extra", f"{HEAD} train", f"{HEAD} train 2 {NEXT[:9]}",
                      f"{HEAD} train 0 {NEXT}", f"{HEAD} train 1 {NEXT}",
                      f"{HEAD} train 2 {NEXT} extra", f"{HEAD} train 2 {NEXT.upper()}"]:
            with self.subTest(claim=claim), self.lock(self.jobs / "1.lock", claim):
                view = self.plan(row(1), row(2), train=True)
                self.assertEqual(view["active"][0]["lane"], "unknown")
                self.assertTrue(view["final_busy"])
                self.assertEqual(selected(view), [])

    def test_waiting_merge_blocks_even_when_displayed_as_running(self):
        self.receipt(1, merge_state="queued")
        with self.lock(self.jobs / "1.lock", f"{HEAD} final"):
            view = self.plan(row(1), row(2), train=True)
            self.assertEqual(view["items"][0]["state"], "running")
            self.assertEqual(selected(view), [])
        self.receipt(1, merge_state="failed", reason="merge_result_unconfirmed",
                     queue_lane="train", exit="1", review_result="not_clean")
        with self.lock(self.jobs / "1.lock", f"{HEAD} verify"):
            view = self.plan(row(1, final=False), row(2), train=True)
            self.assertTrue(view["final_busy"])
            self.assertEqual(selected(view), [])
        view = self.plan(row(1), row(2))
        self.assertEqual(view["items"][0]["state"], "waiting_merge")
        self.assertEqual(selected(view), [])

    def test_capacity_and_verify_priority(self):
        self.lock(self.jobs / "1.lock", f"{HEAD} final")
        rows = [row(1), row(2), row(3)]
        self.assertEqual(selected(self.plan(*rows, train=True, slots=1)), [])
        self.assertEqual(selected(self.plan(*rows, train=True)), [(2, "train")])
        verify = row(4, final=False)
        self.assertEqual(selected(self.plan(*rows, verify, train=True)), [(4, "verify")])
        self.assertEqual(selected(self.plan(*rows, verify, train=True, slots=4)),
                         [(4, "verify"), (2, "train")])
        self.lock(self.receipts / ".lock")
        self.lock(self.receipts / ".lock-ci-2")
        self.assertEqual(selected(self.plan(*rows, train=True)), [])

    def test_resume_retries_and_reserved_pr_cannot_follow(self):
        self.lock(self.jobs / "1.lock", f"{HEAD} final")
        self.receipt(2)
        self.receipt(3, exit="3", merge_state="env_retry")
        self.receipt(4, merge_state="blocked", reason="review_unavailable")
        self.receipt(5, merge_state="failed", reason="merge_request_failed")
        self.lock(self.jobs / "6.lock", f"{NEXT} verify")
        self.receipt(7, base_sha=NEXT)
        view = self.plan(*(row(i) for i in range(1, 8)), train=True, slots=4)
        self.assertEqual([item["state"] for item in view["items"][1:]],
                         ["resume", "retry_environment", "retry_review", "retry_merge",
                          "reserved", "refresh_base"])
        self.assertEqual(selected(view), [(7, "train")])

    def test_wake_after_parent_exits_and_worker_crash_recovery(self):
        parent = self.lock(self.jobs / "1.lock", f"{HEAD} final")
        follower = self.lock(self.jobs / "2.lock", f"{NEXT} train 1 {HEAD}\n")
        self.receipt(4, exit="3", merge_state="env_retry", ci_result="infra_error")
        rows = [row(2, NEXT), row(3), row(4, final=False)]
        view = self.plan(row(1), *rows, slots=4, train=True, wake=True)
        self.assertEqual(selected(view), [])
        self.assertEqual(view["active"][1], dict(pr=2, head=NEXT, lane="train", status="active",
                                                parent_pr=1, parent_head=HEAD))
        parent.close()
        for train in (False, True):
            view = self.plan(*rows, train=train, wake=True)
            self.assertTrue(view["final_busy"])
            self.assertEqual(selected(view), [])
        self.assertEqual(view["train"], dict(enabled=True, leader=dict(pr=1, head=HEAD),
                                              follower=dict(pr=2, head=NEXT)))
        follower.close()  # A crash leaves the lock file but releases fd 7.
        view = self.plan(*rows, train=True, wake=True)
        self.assertFalse(view["final_busy"])
        self.assertEqual(selected(view), [(2, "final")])
        self.assertEqual(selected(self.plan(*rows, train=True)), [(2, "final"), (4, "verify")])

    def test_speculative_receipts_cannot_grant_pass_or_veto(self):
        self.receipt(1, merge_state="deferred")
        self.receipt(2, merge_state="deferred", review_result="not_clean")
        self.receipt(3, merge_state="deferred", reason="train_base_moved", queue_lane="train")
        self.receipt(4, merge_state="deferred", reason="base_moved", exit="3")
        self.receipt(5, queue_lane="train")
        self.receipt(6, queue_lane="train", merge_state="failed")
        self.receipt(7, queue_lane="train", review_result="not_clean")
        self.receipt(8, queue_lane="train")
        self.receipt(9, merge_state="base_raced", reason="main_moved_during_merge")
        self.receipt(10, merge_state="base_raced", reason="train_landed_tree_mismatch", queue_lane="train")
        view = self.plan(*(row(i, final=i not in (1, 8)) for i in range(1, 11)))
        self.assertEqual([item["state"] for item in view["items"]],
                         ["pending", "pending", "refresh_base", "refresh_base", "pending",
                          "pending", "pending", "pending", "reconcile", "reconcile"])
        self.assertEqual([item["owner"] for item in view["items"][-2:]], ["operator", "operator"])

    def test_one_admission_survives_view_loss_and_deferred_fallback(self):
        parent = self.lock(self.jobs / "1.lock", f"{HEAD} final")
        rows = [row(2, NEXT), row(3)]
        view = self.plan(row(1), *rows, train=True)
        self.assertEqual(selected(view), [(2, "train")])
        queue.publish(self.jobs, view)
        self.receipt(2, head_sha=NEXT, queue_lane="train", merge_state="deferred",
                     train_final_only="1", train_parent_pr="1", train_parent_head=HEAD,
                     train_origin_base=BASE, train_ci_result="pass", train_ci_head=NEXT,
                     train_ci_tree=HEAD, merge_commit="")
        wake = self.plan(row(1), *rows, train=True, wake=True)
        self.assertEqual(selected(wake), [])
        queue.publish(self.jobs, wake)
        (self.jobs / "tachi-queue.json").unlink()
        self.assertEqual(selected(self.plan(row(1), *rows, train=True)), [])
        self.assertEqual(selected(self.plan(row(1), *rows, train=True, base=NEXT)), [(3, "train")])
        parent.close()
        with self.lock(self.jobs / "1.lock", f"{NEXT} final"):
            self.assertEqual(selected(self.plan(row(1, NEXT), *rows, train=True)), [(3, "train")])
        with self.lock(self.jobs / "4.lock", f"{HEAD} final"):
            self.assertEqual(selected(self.plan(row(4), *rows, train=True)), [(3, "train")])

    def test_crash_between_publication_and_reservation_spends_only_this_leader(self):
        text = row(1) + "\n" + row(2, NEXT)
        with self.lock(self.jobs / "1.lock", f"{HEAD} final"):
            result = self.invoke(text, "--train-for", "1", HEAD)
            self.assertEqual(result.stdout, f"2 {NEXT} train 1 {HEAD}\n", result.stderr)
            # No follower lock or receipt survives. An ordinary pass in
            # rollback mode must not forget the still-held leader's claim.
            self.assertEqual(self.invoke(text).returncode, 0)
            (self.jobs / "tachi-queue.json").unlink()
            preview = self.invoke(text, "--train-plan", save=False)
            self.assertEqual(selected(json.loads(preview.stdout)), [])
            result = self.invoke(text, "--train", "--wake")
            self.assertEqual((result.returncode, result.stdout), (0, ""), result.stderr)
        self.assertEqual(self.invoke(text, "--train").stdout, f"1 {HEAD} final\n")
        with self.lock(self.jobs / "1.lock", f"{HEAD} final"):
            self.assertEqual(self.invoke(text, "--train").stdout, f"2 {NEXT} train 1 {HEAD}\n")

    def test_fallback_retains_fifo_and_final_only_is_bound_to_full_head(self):
        parent = self.lock(self.jobs / "1.lock", f"{HEAD} final")
        rows = [row(1), row(9)]
        queue.publish(self.jobs, self.plan(*rows, train=True))
        with self.lock(self.jobs / "9.lock", f"{HEAD} train 1 {HEAD}"):
            running = self.plan(*rows, row(2), train=True, now=110)
            self.assertEqual(running["items"][-1]["lane"], "final")
            queue.publish(self.jobs, running)
        self.receipt(9, merge_state="deferred", queue_lane="train", train_final_only="1")
        view = self.plan(*rows, row(2), train=True, base=NEXT, now=120)
        self.assertEqual(selected(view), [(2, "train")])
        self.assertTrue(view["items"][-1]["train_final_only"])
        parent.close()
        self.assertEqual(selected(self.plan(row(2), row(9), now=130)), [(9, "final")])
        with self.lock(self.jobs / "3.lock", f"{NEXT} final"):
            new = HEAD[:9] + "f" * 31
            view = self.plan(row(3, NEXT), row(9, new), train=True, now=140)
            self.assertEqual(selected(view), [(9, "train")])
            self.assertEqual(view["items"][-1]["since"], 140)
            self.receipt(9, merge_state="deferred", queue_lane="final")
            self.assertEqual(selected(self.plan(row(3, NEXT), row(9), train=True)), [(9, "train")])


if __name__ == "__main__":
    unittest.main()
