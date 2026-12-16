#!/usr/bin/env python3
"""One-shot, read-only PR handoff for repositories using Tachi's Full CI profile."""

from __future__ import annotations

import argparse
import datetime as dt
import fcntl
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
from urllib.parse import quote

from tachi_edge import atomic_write


SCHEMA = "tachi.ci.handoff.v1"
WORKFLOW = ".github/workflows/ci.yml"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def positive(value):
    require(type(value) is int and value > 0, "expected a positive integer")
    return value


def sha(value):
    require(isinstance(value, str) and re.fullmatch("[a-f0-9]{40}", value), "expected a full Git SHA")
    return value


def github(repo, path, *, job_log=False):
    # Never follow an API URL supplied by an event, a PR or a workflow.
    # Job logs may contain terminal escapes. Capture the bytes in a private
    # pipe and never print or persist them.
    flags = ["--allow-escape-sequences"] if job_log else []
    try:
        output = subprocess.check_output(
            ["gh", "api", "--hostname", "github.com", "--method", "GET", *flags, f"repos/{repo}/{path}"],
            stdin=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=30,
        )
    except (OSError, subprocess.SubprocessError) as error:
        raise ValueError(f"GitHub read failed at {path.split('/')[0]}, run reconcile to recover") from error
    return output if job_log else json.loads(output)


def pull(repo, number):
    item = github(repo, f"pulls/{number}")
    require(item["number"] == number and item["state"] in ("open", "closed")
            and type(item["merged"]) is bool and type(item["draft"]) is bool,
            "unconfirmed pull request")
    for side in ("base", "head"):
        ref = item[side]
        require(ref["repo"]["full_name"].lower() == repo.lower() and ref["ref"],
                "expected a same-repository pull request")
        sha(ref["sha"])
    require(item["base"]["repo"]["id"] == item["head"]["repo"]["id"], "repository mismatch")
    if item["merged"]:
        require(item["state"] == "closed", "inconsistent merge state")
        sha(item["merge_commit_sha"])
    return item


def branch_head(repo, branch):
    # pulls/{number}.base.sha can stay at the original comparison commit.
    require(not set(branch.split("/")) & {"", ".", ".."}, "invalid base reference")
    ref = github(repo, "git/ref/heads/" + quote(branch, safe="/"))
    require(ref["ref"] == f"refs/heads/{branch}" and ref["object"]["type"] == "commit",
            "target branch mismatch")
    return sha(ref["object"]["sha"])


def iso_timestamp(value):
    if not isinstance(value, str) or not value:
        return None
    parsed = dt.datetime.fromisoformat(value.replace("Z", "+00:00"))
    require(parsed.tzinfo is not None, "expected timezone-aware timestamp")
    return parsed.astimezone(dt.timezone.utc)


def latest_run(repo, pr):
    head = pr["head"]["sha"]
    data = github(repo, f"actions/workflows/ci.yml/runs?head_sha={head}&event=pull_request&per_page=100")
    runs = data["workflow_runs"]
    require(len(runs) == data["total_count"], "incomplete run list")
    candidates = []
    for run in runs:
        require(run["head_sha"] == head and run["event"] == "pull_request" and run["path"] == WORKFLOW
                and run["repository"]["full_name"].lower() == repo.lower(),
                "workflow identity mismatch")
        head_repo = run.get("head_repository")
        if (run["head_branch"] != pr["head"]["ref"]
                or not isinstance(head_repo, dict)
                or head_repo.get("full_name", "").lower() != repo.lower()):
            continue
        # A SHA may be used by more than one PR. A run without an association
        # must never expose an older green result as the current attempt.
        require(run["pull_requests"], "unassociated workflow run")
        for link in run["pull_requests"]:
            if link["number"] != pr["number"]:
                continue
            require(link["id"] == pr["id"] and link["head"]["sha"] == head
                    and link["head"]["ref"] == pr["head"]["ref"]
                    and all(link[k]["repo"]["id"] == pr[k]["repo"]["id"] for k in ("base", "head")),
                    "workflow pull request mismatch")
            candidate = dict(
                number=positive(run["run_number"]), run=positive(run["id"]),
                suite=positive(run["check_suite_id"]),
                attempt=positive(run["run_attempt"]), linked_base=sha(link["base"]["sha"]),
                linked_ref=link["base"]["ref"], status=run["status"], conclusion=run["conclusion"],
            )
            if run.get("run_started_at"):
                candidate["started_at"] = run["run_started_at"]
            candidates.append(candidate)
    require(len({item["number"] for item in candidates}) == len(candidates), "ambiguous workflow links")
    if len(candidates) <= 1:
        return next(iter(candidates), None)
    # Reopening a PR can create another run on the same commit. Rerunning
    # the older one increments its attempt without changing its run number.
    for candidate in candidates:
        if candidate["status"] != "completed":
            return candidate
    data = github(repo, f"commits/{head}/check-runs?check_name=acceptance&filter=latest&per_page=100")
    checks = data["check_runs"]
    require(len(checks) == data["total_count"], "incomplete commit checks")
    candidate_suites = {item["suite"]: item for item in candidates}
    matches = [check for check in checks if check["name"] == "acceptance"
               and check["app"]["id"] == 15368 and check["head_sha"] == head]
    require(matches and all(check["status"] == "completed" for check in matches),
            "ambiguous current acceptance")
    matched = []
    for check in matches:
        suite_id = check["check_suite"]["id"]
        require(suite_id in candidate_suites, "acceptance belongs to a different workflow")
        matched.append((positive(check["id"]), check, candidate_suites[suite_id]))
    _, check, chosen = max(matched, key=lambda item: item[0])
    # A newer run (or later rerun) that failed before creating an `acceptance`
    # check-run leaves GitHub's latest `acceptance` pointing at an older green
    # suite. Never promote that older green over a strictly newer run.
    if check["conclusion"] == "success":
        chosen_started = iso_timestamp(chosen.get("started_at"))
        newer = []
        for item in candidates:
            if item["suite"] == chosen["suite"]:
                continue
            item_started = iso_timestamp(item.get("started_at"))
            if (chosen["attempt"] == 1 and item["number"] > chosen["number"]) or (
                chosen_started is not None and item_started is not None and item_started > chosen_started
            ):
                newer.append((item_started or dt.datetime.min.replace(tzinfo=dt.timezone.utc),
                              item["number"], item["attempt"], item))
        if newer:
            return max(newer, key=lambda entry: entry[:3])[3]
    return dict(chosen, latest_job=positive(check["id"]), latest_conclusion=check["conclusion"])


def failure_reason(repo, jobs):
    # Only the required Mac job can explain these two infrastructure cases.
    # A failed assertion, a cancelled run or a red observer alone proves neither.
    for job in jobs:
        if job["name"] != "Rust workspace" or job["conclusion"] not in ("cancelled", "timed_out"):
            continue
        if job["conclusion"] == "timed_out":
            return "timeout"
        annotations = github(repo, f"check-runs/{positive(job['id'])}/annotations?per_page=100")
        for entry in annotations:
            if entry["annotation_level"] != "failure":
                continue
            message = entry["message"]
            if message.startswith("The job has exceeded the maximum execution time of "):
                return "timeout"
            if message.startswith("The job was not acquired by Runner of type hosted"):
                return "runner_unavailable"
    return "acceptance_failed"


def source_identity(repo, job, head):
    # A workflow's PR link follows retargets. Only the identity recorded by
    # candidate_identity.py during this job describes the tested checkout.
    log = github(repo, f"actions/jobs/{job}/logs", job_log=True)
    lines = [line.partition(b" ")[2] for line in log.splitlines() if b'"source_identity_only"' in line]
    require(len(lines) == 1, "missing or ambiguous checkout identity")
    record = json.loads(lines[0])
    require(record["schema_version"] == 1 and record["scope"] == "source_identity_only"
            and record["acceptance_granted"] is False and record["requested_head"] == head,
            "checkout identity mismatch")
    return dict(base=sha(record["base"]), checkout=sha(record["checkout_sha"]),
                tree=sha(record["checkout_tree"]))


def check_ci(repo, pr):
    run = latest_run(repo, pr)
    if not run:
        return None, "waiting_ci", "no_run"
    if run["status"] != "completed":
        return run, "waiting_ci", run["status"]
    jobs = github(repo, f"actions/runs/{run['run']}/attempts/{run['attempt']}/jobs?per_page=100")
    rows = jobs["jobs"]
    require(len(rows) == jobs["total_count"] and all(
        row["run_id"] == run["run"] and row["run_attempt"] == run["attempt"]
        and row["head_sha"] == pr["head"]["sha"] for row in rows
    ), "incomplete or mismatched CI jobs")
    gates = [j for j in rows if j["name"] == "acceptance"]
    if not gates:
        return run, "needs_triage", "missing_acceptance"
    require(len(gates) == 1 and gates[0]["status"] == "completed", "ambiguous acceptance")
    gate = gates[0]
    if "latest_job" in run:
        require(run["latest_job"] == gate["id"] and run["latest_conclusion"] == gate["conclusion"],
                "current acceptance does not match the selected attempt")
    result = dict(run, acceptance=gate["conclusion"], job=positive(gate["id"]))
    if result["acceptance"] != "success":
        return result, "needs_triage", failure_reason(repo, rows)
    result.update(source_identity(repo, result["job"], pr["head"]["sha"]))
    require(latest_run(repo, pr) == run, "CI changed during readback")
    return result, None, None


def observe(task):
    repo, number = task["repo"], task["pr"]
    pr = pull(repo, number)
    snapshot = dict(
        head=pr["head"]["sha"], base_ref=pr["base"]["ref"], pr_base=pr["base"]["sha"], base=None,
        auto_merge=pr["auto_merge"] is not None, merged=pr["merged"], ci=None,
    )
    if pr["merged"]:
        snapshot["merge_commit"] = pr["merge_commit_sha"]
        return snapshot, "merged_observed" if snapshot["base_ref"] == "main" else "merged_elsewhere", None
    if pr["state"] == "closed":
        return snapshot, "closed_observed", None
    if pr["draft"]:
        return snapshot, "draft", None
    for parent in task["after"]:
        upstream = pull(repo, parent)
        if not upstream["merged"] or upstream["base"]["ref"] != "main":
            snapshot["dependency"] = parent
            return snapshot, ("waiting_dependency" if upstream["state"] == "open"
                              else "blocked_dependency"), None
    if snapshot["base_ref"] != "main":
        return snapshot, "needs_retarget", None
    if pr["mergeable"] is False:
        return snapshot, "conflict", None
    snapshot["ci"], decision, reason = check_ci(repo, pr)
    # Do not combine a successful job from one head with another PR revision.
    final = pull(repo, number)
    require(all(final[k] == pr[k] for k in ("id", "state", "draft", "merged"))
            and all(final[k][field] == pr[k][field]
                    for k in ("head", "base") for field in ("ref", "sha")),
            "pull request changed during readback")
    snapshot["auto_merge"] = final["auto_merge"] is not None
    if final["mergeable"] is False:
        return snapshot, "conflict", None
    if decision is None and final["mergeable"] is not True:
        return snapshot, "needs_revalidation", "mergeability_unknown"
    if decision is None and final["mergeable_state"] not in ("clean", "unstable"):
        return snapshot, "needs_revalidation", "github_" + final["mergeable_state"]
    return snapshot, decision, reason


def readback(task, review):
    observed, decision, reason = observe(task)
    if not observed["merged"] and decision != "closed_observed":
        observed["base"] = branch_head(task["repo"], observed["base_ref"])
    if decision is None and observed["ci"]["base"] != observed["base"]:
        # Only a tested ancestor can use the non-strict main policy. A
        # sibling branch's prose-only run may have skipped required Rust.
        tested = observed["ci"]["base"]
        relation = github(task["repo"], f"compare/{tested}...{observed['base']}?per_page=1")
        require(relation["base_commit"]["sha"] == tested, "unexpected comparison base")
        if relation["status"] == "ahead" and relation["merge_base_commit"]["sha"] == tested:
            reason = "base_changed"
        else:
            decision, reason = "needs_revalidation", "ci_base_not_ancestor"
    scope = {k: observed[k] for k in ("head", "base_ref", "base")}
    if task["review"] and task["review"] != scope:
        task["review"] = None
        task["review_invalidated"] = True
    review_error = None
    if review is not None:
        if review == scope and not observed["merged"] and decision not in ("closed_observed", "draft"):
            task["review"] = scope
            task["review_invalidated"] = False
        else:
            review_error = "review does not match the open pull request"
    if decision is None:
        if task["review"] == scope:
            decision = "auto_merge_observed" if observed["auto_merge"] else "needs_authorization"
        elif reason == "base_changed":
            decision = "needs_revalidation"
        elif observed["head"] != task["submitted_head"] or task["review_invalidated"]:
            decision = "needs_rereview"
        else:
            decision = "needs_review"
    task.update(observed=observed, decision=decision, reason=reason, needs_reconcile=False,
                checked_at=dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds"))
    return review_error


def receipt(args):
    require(re.fullmatch(r"[A-Za-z0-9_.:-]{1,128}", args.receipt), "invalid receipt ID")
    if args.source == "pi":
        return dict(previous_head=sha(args.previous_head), head=sha(args.head))
    if args.source == "ci":
        return dict(head=sha(args.head), run=positive(args.run), attempt=positive(args.attempt))
    return {}


def report(task):
    result = {k: v for k, v in task.items() if k != "receipts"}
    result["receipt_counts"] = {key: len(entries) for key, entries in task["receipts"].items()}
    if task["needs_reconcile"]:
        result["previous_observation"] = result.pop("observed", None)
    else:
        observed = task["observed"]
        ci = observed["ci"] or {}
        result["matching_receipts"] = dict(
            pi=sorted(key for key, item in task["receipts"]["pi"].items() if item["head"] == observed["head"]),
            ci=sorted(key for key, item in task["receipts"]["ci"].items()
                      if item == dict(head=observed["head"], run=ci.get("run"), attempt=ci.get("attempt"))),
        )
    return result


def load(path, repo, number):
    require(stat.S_ISREG(path.lstat().st_mode), "expected a regular handoff file")
    task = json.loads(path.read_bytes())
    require(task["schema"] == SCHEMA and task["repo"].lower() == repo.lower()
            and task["pr"] == number, "incompatible handoff state")
    return task


def save(path, task):
    atomic_write(path, json.dumps(task, sort_keys=True).encode())


def process(args, number, path):
    if args.command == "status":
        return report(load(path, args.repo, number))
    with path.with_suffix(".lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if args.command == "submit":
            after = sorted(set(positive(p) for p in args.after))
            require(number not in after and len(after) <= 32, "invalid upstream list")
            if not path.exists():
                task = dict(schema=SCHEMA, repo=args.repo, pr=number, after=after,
                            submitted_head=sha(args.head), review=None, review_invalidated=False,
                            receipts=dict(pi={}, ci={}, github={}))
            else:
                task = load(path, args.repo, number)
                require((task["submitted_head"], task["after"]) == (sha(args.head), after),
                        "different submission already exists")
                if not task["needs_reconcile"]:
                    return report(task)
        else:
            task = load(path, args.repo, number)
            if (args.command == "reconcile" and args.pr is None
                    and task["decision"] in ("closed_observed", "merged_observed", "merged_elsewhere")):
                return None
        if args.command == "notify":
            item = receipt(args)
            records = task["receipts"][args.source]
            if args.receipt in records:
                require(records[args.receipt] == item, "conflicting receipt")
                if not task["needs_reconcile"]:
                    return report(task)
            else:
                require(len(records) < 4096, "receipt limit reached")
                records[args.receipt] = item
        review = None
        if args.command == "review":
            review = dict(head=sha(args.head), base=sha(args.base), base_ref="main")
        # Persist both the wake-up and the obligation to refresh before doing
        # network I/O. No stale positive decision survives an interrupted read.
        task.update(needs_reconcile=True, decision="readback_required", reason=None)
        save(path, task)
        review_error = readback(task, review)
        save(path, task)
        if review_error:
            raise ValueError(review_error)
        return report(task)


def parse_args():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--state", required=True, type=Path, help="private local directory for PR receipts")
    parser.add_argument("--repo", required=True, help="GitHub owner/name using main and ci.yml")
    parser.add_argument("--pr", type=int, help="PR number, omit for a repository status or reconciliation")
    commands = parser.add_subparsers(dest="command", required=True)
    submit = commands.add_parser("submit", help="register a handed-off commit and its dependencies")
    submit.add_argument("--head", required=True)
    submit.add_argument("--after", action="append", default=[], type=int, metavar="PR")
    review = commands.add_parser("review", help="record a completed independent review locally")
    review.add_argument("--head", required=True)
    review.add_argument("--base", required=True, help="reviewed main SHA")
    commands.add_parser("status", help="read the local snapshot without contacting GitHub")
    commands.add_parser("reconcile", help="read back one PR, or all unfinished submissions once")
    sources = commands.add_parser("notify", help="record a wake-up and refresh the PR").add_subparsers(
        dest="source", required=True)
    for source in ("pi", "ci", "github"):
        notice = sources.add_parser(source)
        notice.add_argument("--receipt", required=source != "github",
                            help="opaque delivery ID, or one ID per stdin line for github")
        if source == "pi":
            notice.add_argument("--previous-head", required=True)
        if source in ("pi", "ci"):
            notice.add_argument("--head", required=True)
        if source == "ci":
            notice.add_argument("--run", type=int, required=True)
            notice.add_argument("--attempt", type=int, required=True)
    args = parser.parse_args()
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9-]{0,38}/[A-Za-z0-9_][A-Za-z0-9_.-]{0,99}", args.repo):
        parser.error("expected GitHub owner/name")
    if args.pr is None and args.command not in ("status", "reconcile"):
        parser.error("--pr is required for this command")
    return args


ERRORS = (ValueError, TypeError, KeyError, AttributeError, OSError, subprocess.SubprocessError)


def main():
    args = parse_args()
    if args.command == "submit":
        args.state.mkdir(mode=0o700, exist_ok=True)
    info = args.state.lstat()
    require(stat.S_ISDIR(info.st_mode) and info.st_uid == os.getuid() and not info.st_mode & 0o077,
            "expected a private, owner-only state directory")
    prefix = args.repo.lower().replace("/", "+") + "+"
    if args.pr is None:
        errors = False
        for path in sorted(args.state.glob(prefix + "*.json")):
            try:
                number = positive(int(path.stem.removeprefix(prefix)))
                result = process(args, number, path)
                if result:
                    print(json.dumps(result, sort_keys=True), flush=True)
            except ERRORS:
                print(f"handoff unavailable for {path.name}", file=sys.stderr)
                errors = True
        return int(errors)
    path = args.state / f"{prefix}{positive(args.pr)}.json"
    if args.command == "notify" and args.source == "github" and args.receipt is None:
        while line := sys.stdin.buffer.readline(130):
            args.receipt = line.decode("ascii").removesuffix("\n")
            print(json.dumps(process(args, args.pr, path), sort_keys=True), flush=True)
    else:
        print(json.dumps(process(args, args.pr, path), sort_keys=True))
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except ERRORS as error:
        # Remote data and CLI diagnostics may contain private PR text.
        reason = str(error) if type(error) is ValueError else type(error).__name__
        print(f"CI handoff failed: {reason}", file=sys.stderr)
        sys.exit(1)
