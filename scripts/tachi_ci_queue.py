#!/usr/bin/env python3
"""Plan one bounded CI admission from a complete Lander snapshot. Never launch or merge."""

from __future__ import annotations

import argparse
import errno
import fcntl
import json
import os
from pathlib import Path
import re
import sys
import tempfile
import time

SCHEMA = "tachi.ci.queue.v1"
SHA = re.compile("[0-9a-f]{40}")
ATTEMPT = re.compile(r"attempt\.[A-Za-z0-9]+")
ELIGIBLE = {"pending", "resume", "refresh_base", "retry_environment", "retry_review", "retry_merge"}


def require(ok, message):
    if not ok:
        raise ValueError(message)


def parse_snapshot(lines):
    # The poller has already paginated GitHub and derived the merge ceiling.
    # Keep refs out of the durable view. Neither labels nor branch names are commands.
    pulls = {}
    for line in lines:
        if not line.strip():
            continue
        number, head, _, target, draft, final, comparison = line.rstrip("\n").split(" ")
        require(re.fullmatch("[1-9][0-9]*", number) and SHA.fullmatch(head)
                and SHA.fullmatch(comparison) and target
                and draft in ("true", "false") and final in ("true", "false"),
                "malformed PR snapshot")
        pr = int(number)
        require(pr not in pulls and len(pulls) < 999, "duplicate or incomplete PR snapshot")
        pulls[pr] = dict(pr=pr, head=head, main=target == "main", draft=draft == "true",
                         lane="final" if final == "true" else "verify")
    return pulls


def busy(stream):
    try:
        fcntl.flock(stream, fcntl.LOCK_SH | fcntl.LOCK_NB)
    except OSError as error:
        if error.errno not in (errno.EACCES, errno.EAGAIN):
            raise
        return True
    return False


def occupied(path):
    try:
        with path.open("rb") as stream:
            return busy(stream)
    except FileNotFoundError:
        return False


def active_jobs(directory, pulls):
    # Never unlink or truncate lock files. fd 7 survives CI release, in-process
    # head refresh, review and merge. Count old workers even if the PR closed.
    active = {}
    for path in directory.iterdir():
        match = re.fullmatch(r"([1-9][0-9]*)\.lock", path.name)
        if not match:
            continue
        with path.open("rb") as stream:
            if not busy(stream):
                continue
            claim = re.fullmatch(rb"([0-9a-f]{40}) (final|verify)\n?", stream.read(128))
        pr = int(match[1])
        head, lane = (claim[1].decode(), claim[2].decode()) if claim else (None, "unknown")
        if pr not in pulls:
            status = "not_open"
        elif not pulls[pr]["main"]:
            status = "waiting_parent"
        elif pulls[pr]["draft"]:
            status = "draft"
        elif not head:
            status = "unknown"
        elif pulls[pr]["head"] != head:
            status = "head_changed"
        else:
            status = "active"
        active[pr] = dict(head=head, lane=lane, status=status)
    return active


def read_receipt(directory, pr, head):
    try:
        data = (directory / f"{pr}-{head[:9]}.rc").read_text(encoding="utf-8")
    except FileNotFoundError:
        return {}
    fields = {}
    for line in data.splitlines():
        key, sep, value = line.partition("=")
        require(sep and key not in fields, "ambiguous Lander receipt")
        fields[key] = value
    # The filename has only a nine-character prefix.
    require(SHA.fullmatch(fields.get("head_sha", "")), "invalid receipt identity")
    return fields if fields["head_sha"] == head else {}


def classify(pull, receipt, base, docs):
    if not pull["main"]:
        return "waiting_parent"
    if pull["draft"]:
        return "draft"
    if not receipt:
        return "pending"
    merge, reason = receipt.get("merge_state"), receipt.get("reason")
    exit_code = receipt.get("exit")
    if exit_code == "1":
        return "handoff_infra" if merge == "infra_failed" else "handoff_code"
    if merge in ("superseded", "merged"):
        return "reconcile"
    if merge == "review_blocked" or receipt.get("review_result") == "not_clean":
        return "handoff_review"
    if merge == "blocked" and reason in ("review_unavailable_exhausted", "review_input_incomplete"):
        return "handoff_review"
    if exit_code not in ("0", "3"):
        return "reconcile"
    if merge == "queued" or reason == "merge_result_unconfirmed":
        # No second request while GitHub could still be merging this head.
        return "waiting_merge"
    passed = (receipt.get("ci_result") == "pass"
              and all(SHA.fullmatch(receipt.get(k, "")) for k in ("base_sha", "verify_head", "verify_tree"))
              and ATTEMPT.fullmatch(receipt.get("attempt", ""))
              and receipt.get("ci_lane") in (("full", "docs") if docs else ("full",)))
    if passed and pull["lane"] == "verify":
        return "verified_only"
    if exit_code == "3":
        return "retry_environment"
    if merge == "deferred":
        return "refresh_base" if reason == "base_moved" else "pending"
    if reason == "review_unavailable":
        return "retry_review"
    if not passed:
        return "pending"
    # Only the worker may validate Git objects, review evidence and merge.
    if receipt["base_sha"] != base:
        return "refresh_base"
    return "resume" if merge == "not_requested" else "retry_merge"


def select(items, free, final_busy, wake):
    dispatch = []
    # Current-base passes can finish without launching CI. Preserve FIFO
    # across main changes; move a failed attempt behind untouched candidates.
    ready = (item for item in items if item["state"] in ELIGIBLE
             and not (wake and item["state"].startswith("retry_")))

    def priority(row):
        return row["state"] != "resume", row["since"], row["state"].startswith("retry_"), row["pr"]

    for item in sorted(ready, key=priority):
        if not free:
            break
        if item["lane"] == "final":
            if final_busy:
                continue
            final_busy = True
        dispatch.append({k: item[k] for k in ("pr", "head", "lane")})
        free -= 1
    return dispatch


def plan(home, pulls, repo, base, slots, docs, now, *, wake=False):
    directory = home / "accept-poller"
    receipts = home / "hv-receipts"
    require(receipts.is_dir(), "missing receipt directory")
    try:
        previous = json.loads((directory / "tachi-queue.json").read_bytes())
    except FileNotFoundError:
        previous = dict(schema=SCHEMA, repo=repo, items=[])
    require(previous["schema"] == SCHEMA and previous["repo"] == repo, "different queue identity")
    old = {row["pr"]: row for row in previous["items"]}
    active = active_jobs(directory, pulls)
    # Each Lander job also holds a PR lock. Count slot locks separately as
    # a floor, including slots occupied without a visible PR reservation.
    taken = sum(occupied(receipts / (".lock" if k == 1 else f".lock-ci-{k}"))
                for k in range(1, slots + 1))
    free = max(0, slots - max(len(active), taken))
    items, retired = [], []
    for pr, former in old.items():
        if pr not in pulls or pulls[pr]["head"] != former["head"]:
            retired.append(dict(pr=pr, head=former["head"],
                                reason="replaced" if pr in pulls else "not_open"))
    for pr, pull in sorted(pulls.items()):
        head = pull["head"]
        try:
            rc = read_receipt(receipts, pr, head)
        except ValueError:
            # Malformed evidence quarantines one PR. A storage error fails the tick.
            rc = {"exit": "invalid"}
        state = classify(pull, rc, base, docs)
        attempt = rc.get("attempt", "")
        item = dict(pr=pr, head=head, lane=pull["lane"], state=state)
        if ATTEMPT.fullmatch(attempt):
            item["attempt"] = attempt
        if SHA.fullmatch(rc.get("base_sha", "")):
            item["tested_base"] = rc["base_sha"]
        if pr in active and state not in ("draft", "waiting_parent"):
            item["state"] = "running" if active[pr]["status"] == "active" else "reserved"
        elif state in ("handoff_infra", "reconcile"):
            item["owner"] = "operator"
        elif state in ("handoff_review", "handoff_code"):
            item["owner"] = "author"
        if state in ELIGIBLE or pr in active:
            former = old.get(pr, {})
            same = former.get("head") == head and former.get("lane") == pull["lane"]
            retry = state.startswith("retry_") and former.get("attempt") != item.get("attempt")
            item["since"] = former.get("since", now) if same and not retry else now
            require(type(item["since"]) is int, "invalid queue age")
        items.append(item)
    final_busy = (occupied(receipts / ".lock-merge")
                  or any(job["lane"] != "verify" for job in active.values())
                  or any(item["state"] == "waiting_merge" for item in items))
    dispatch = select(items, free, final_busy, wake)
    return dict(schema=SCHEMA, repo=repo, target="main", base=base, observed=now, slots=slots,
                occupied_slots=taken, free=free, final_busy=final_busy,
                active=[dict(pr=pr, **job) for pr, job in sorted(active.items())],
                retired=retired, items=items, dispatch=dispatch)


def publish(directory, view):
    # This file is an observation, not a lease or a job journal. Losing it
    # costs queue age only. Recovery recomputes work from GitHub, locks and receipts.
    with tempfile.NamedTemporaryFile(dir=directory, prefix=".tachi-queue.", delete=False) as stream:
        tmp = Path(stream.name)
        try:
            stream.write((json.dumps(view, separators=(",", ":")) + "\n").encode())
            stream.flush()
            os.fsync(stream.fileno())
            tmp.replace(directory / "tachi-queue.json")
        finally:
            tmp.unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", required=True)
    parser.add_argument("--base", required=True, help="current main SHA, not the PR comparison point")
    parser.add_argument("--slots", type=int, choices=range(1, 5), required=True)
    parser.add_argument("--docs-lane", choices=("0", "1"), default="0")
    parser.add_argument("--wake", action="store_true", help="fill freed slots without advancing retries")
    parser.add_argument("--publish", action="store_true", help="under the poller lock, save the view and print assignments")
    args = parser.parse_args()
    require(SHA.fullmatch(args.base) and re.fullmatch(r"[\w.-]+/[\w.-]+", args.repo), "invalid target")
    home = Path.home()
    directory = home / "accept-poller"
    if args.publish:
        require(os.path.samestat(os.fstat(8), (directory / "lock").stat()), "missing poller lock")
        fcntl.flock(8, fcntl.LOCK_EX | fcntl.LOCK_NB)
    pulls = parse_snapshot(sys.stdin)
    view = plan(home, pulls, args.repo, args.base, args.slots, args.docs_lane == "1",
                int(time.time()), wake=args.wake)
    if not args.publish:
        print(json.dumps(view, separators=(",", ":")))
        return
    publish(directory, view)
    for job in view["dispatch"]:
        print(job["pr"], job["head"], job["lane"])


if __name__ == "__main__":
    try:
        main()
    except (KeyError, ValueError, TypeError, OSError) as error:
        sys.exit(f"CI queue unavailable: {error}")
