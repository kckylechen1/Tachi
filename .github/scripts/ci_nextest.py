"""Reuse only a successful, full nextest invocation on the identical landed tree.

The PR job records its digest in a completed Actions step name. Only the setup
job reads GitHub on main. No PR artifact, executable or test log is consumed.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess

from ci_acceptance import classify_jobs, decode
from ci_scope import git


JOBS = {"rust": "Rust workspace", "rust-linux": "Rust workspace (Linux, observational)"}
SHA = re.compile(r"[0-9a-f]{40}")
KEY = re.compile(r"[0-9a-f]{64}")
MARKER = "Full nextest v1 "


def require(condition):
    if not condition:
        raise ValueError("unproven nextest evidence")


def api(route):
    # Only fixed paths and validated identifiers reach gh. Do not follow
    # links from a PR or print API payloads into workflow commands.
    data = subprocess.check_output(
        ["gh", "api", "--hostname", "github.com", "--method", "GET",
         f"repos/{os.environ['GITHUB_REPOSITORY']}/{route}"],
        stdin=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=10,
    )
    return json.loads(data)


def passed(row):
    return row["status"] == "completed" and row["conclusion"] == "success"


def only_observers_failed(rows):
    # Actions reports a failed workflow even when acceptance explicitly
    # excludes an observer. Reject unexplained failures and partial runs.
    plan = Path(__file__).resolve().parents[1] / "acceptance-plan.json"
    _, observers = classify_jobs(decode(plan.read_text(encoding="utf-8")))
    allowed = set()
    if "rust-linux" in observers:
        allowed.add(JOBS["rust-linux"])
    if "physical-db-identity-windows" in observers:
        allowed.update(f"Physical DB identity fallback (Windows, {crate})"
                       for crate in ("tachi-server", "memcore", "tachi-clean"))
    failed = [j for j in rows if not passed(j)]
    return (bool(failed) and len({j["name"] for j in rows}) == len(rows)
            and all(j["name"] in allowed and j["status"] == "completed"
                    and j["conclusion"] == "failure" for j in failed))


def discover(env, read=api):
    """Select one merged PR, one unambiguous run, and jobs from that attempt."""
    repo, commit = env["GITHUB_REPOSITORY"], env["GITHUB_SHA"]
    owner = env["GITHUB_REPOSITORY_OWNER"]
    require(env["GITHUB_EVENT_NAME"] == "push" and env["GITHUB_REF"] == "refs/heads/main"
            and env["GITHUB_RUN_ATTEMPT"] == "1" and SHA.fullmatch(commit))
    pr, = read(f"commits/{commit}/pulls?per_page=2")
    number, head = pr["number"], pr["head"]["sha"]
    require(type(number) is int and number > 0 and SHA.fullmatch(head)
            and pr["state"] == "closed" and pr["merged_at"] and pr["merge_commit_sha"] == commit
            and pr["base"]["ref"] == "main" and pr["user"]["login"] == owner
            and pr["base"]["repo"]["full_name"] == pr["head"]["repo"]["full_name"] == repo)
    route = f"actions/workflows/ci.yml/runs?event=pull_request&head_sha={head}&per_page=2"
    response = read(route)
    run, = response["workflow_runs"]
    run_id, attempt = run["id"], run["run_attempt"]
    require(response["total_count"] == 1 and type(run_id) is int and run_id > 0
            and type(attempt) is int and attempt > 0 and run["status"] == "completed"
            and run["conclusion"] in ("success", "failure")
            and run["event"] == "pull_request" and run["path"] == ".github/workflows/ci.yml"
            and run["repository"]["full_name"] == run["head_repository"]["full_name"] == repo
            and run["head_sha"] == head and run["head_branch"] == pr["head"]["ref"]
            and run["actor"]["login"] == run["triggering_actor"]["login"] == owner)
    # GitHub can drop pull_requests[] when the head branch is deleted.
    # The receipt itself binds the PR number and full head regardless.
    links = run["pull_requests"]
    require(links == [] or (len(links) == 1 and links[0]["number"] == number
                            and links[0]["head"]["sha"] == head and links[0]["base"]["ref"] == "main"))
    data = read(f"actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100")
    rows = data["jobs"]
    require(len(rows) == data["total_count"] and all(
        j["run_id"] == run_id and j["run_attempt"] == attempt and j["head_sha"] == head for j in rows))
    gate, = (j for j in rows if j["name"] == "acceptance")
    require(passed(gate))
    require(passed(run) or only_observers_failed(rows))
    evidence = {}
    for job, name in JOBS.items():
        matches = [j for j in rows if j["name"] == name]
        if len(matches) != 1 or not passed(matches[0]):
            continue
        steps = matches[0]["steps"]
        suites = [s for s in steps if s["name"] == "Run workspace tests"]
        markers = [s for s in steps if isinstance(s["name"], str) and s["name"].startswith(MARKER)]
        if (len(suites) == len(markers) == 1 and passed(suites[0]) and passed(markers[0])
                and markers[0]["number"] > suites[0]["number"]):
            key = markers[0]["name"][len(MARKER):]
            if KEY.fullmatch(key):
                evidence[job] = f"{number}:{head}:{run_id}:{attempt}:{key}"
    if evidence:
        # Don't consume a superseded attempt. Branch deletion can change other
        # metadata while this lookup is running.
        current = read(route)
        latest, = current["workflow_runs"]
        require(current["total_count"] == 1 and latest["id"] == run_id
                and latest["run_attempt"] == attempt and latest["status"] == "completed"
                and latest["conclusion"] == run["conclusion"])
    return evidence


def fingerprint(root, env, number, head):
    require(SHA.fullmatch(env["GITHUB_SHA"]) and SHA.fullmatch(head)
            and re.fullmatch("[1-9][0-9]*", number) and env["GITHUB_JOB"] in JOBS)
    require(git(root, "rev-parse", "HEAD").decode().strip() == env["GITHUB_SHA"]
            and not git(root, "status", "--porcelain", "--untracked-files=normal").strip())
    inputs = {name: env[name] for name in (
        "GITHUB_REPOSITORY", "GITHUB_JOB", "RUNNER_OS", "RUNNER_ARCH", "ImageOS", "ImageVersion",
        "CARGO_BUILD_JOBS", "CARGO_PROFILE_DEV_DEBUG", "CARGO_PROFILE_TEST_DEBUG",
        "CARGO_PROFILE_DEV_STRIP", "CARGO_PROFILE_TEST_STRIP", "NEXTEST_TEST_THREADS", "RUST_TEST_THREADS",
    )}
    require(all(inputs.values()))
    inputs.update({name: value for name, value in env.items() if name.startswith(
        ("CARGO_PROFILE_", "CARGO_BUILD_TARGET", "CARGO_ENCODED_RUSTFLAGS", "RUSTFLAGS", "RUSTDOCFLAGS")
    )})
    # The tree includes manifests, lockfile, feature selection, CI profile and workflow.
    inputs.update(tree=git(root, "rev-parse", "HEAD^{tree}").decode().strip(), pr=number, head=head,
                  rustc=subprocess.check_output(["rustc", "-vV"], text=True, timeout=10),
                  cargo=subprocess.check_output(["cargo", "-V"], text=True, timeout=10),
                  nextest=hashlib.sha256(Path(env["AUDITED_NEXTEST"]).read_bytes()).hexdigest())
    if env["GITHUB_JOB"] == "rust-linux":
        inputs["bwrap"] = hashlib.sha256(Path("/usr/bin/bwrap").read_bytes()).hexdigest()
    return hashlib.sha256(json.dumps(inputs, sort_keys=True).encode()).hexdigest()


def identify(root, env):
    if env["GITHUB_EVENT_NAME"] == "pull_request":
        require(SHA.fullmatch(env["PR_BASE_SHA"])
                and git(root, "rev-parse", "HEAD^1").decode().strip() == env["PR_BASE_SHA"]
                and git(root, "rev-parse", "HEAD^2").decode().strip() == env["PR_HEAD_SHA"])
        return {"key": fingerprint(root, env, env["PR_NUMBER"], env["PR_HEAD_SHA"])}
    if (env["GITHUB_EVENT_NAME"] != "push" or env["GITHUB_REF"] != "refs/heads/main"
            or env["GITHUB_RUN_ATTEMPT"] != "1" or not env.get("PR_EVIDENCE")):
        return {}
    number, head, run, attempt, key = env["PR_EVIDENCE"].split(":")
    require(all(re.fullmatch("[1-9][0-9]*", value) for value in (run, attempt)))
    if key == fingerprint(root, env, number, head):
        return {"source": f"{run}/attempts/{attempt}"}
    return {}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--discover", action="store_true")
    args = parser.parse_args()
    try:
        outputs = (discover(os.environ) if args.discover else
                   identify(Path(__file__).resolve().parents[2], os.environ))
    except (KeyError, IndexError, TypeError, ValueError, OSError, subprocess.SubprocessError):
        print("No confirmed nextest match. Keep normal test execution.")
        return
    if not outputs:
        print("No matching PR evidence. Keep normal test execution.")
        return
    if "source" in outputs:
        url = f"https://github.com/{os.environ['GITHUB_REPOSITORY']}/actions/runs/{outputs['source']}"
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as summary:
            print(f"Reused [full workspace nextest]({url}) on this tree and runner. No fresh JUnit report.", file=summary)
        print(f"Reusing full workspace nextest from {url}")
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as out:
        for name, value in outputs.items():
            print(f"{name}={value}", file=out)


if __name__ == "__main__":
    main()
