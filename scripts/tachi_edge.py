#!/usr/bin/env python3
"""Run one bounded Edge job from a private or project Mac Hub, or recover its receipt."""

import argparse
import datetime as dt
import fcntl
import hashlib
import json
import os
import stat
import subprocess
import sys
import uuid
from contextlib import contextmanager
from pathlib import Path

from dogfood_e2e import Daemon, McpSession, free_port, make_fixture_repo
from dogfood_edge_transport import acknowledge, fetch, submit
from tachi_edge_jobs import (
    FILE_JOBS, JOBS, MAX_BYTES, file_digest, load_node, make_file_manifest, make_manifest,
    snapshot_file, validate_input, verify_file_result, verify_result,
)
from tachi_edge_project import Project
from tachi_edge_stream import FileJobFailed, ack_file, fetch_file, submit_file


MAX_RENEWALS = 60  # Shared by pending waits and pre-fetch renewals across resumes.


def call(session, tool, action, **params):
    ok, receipt, _ = session.call(tool, action=action, **params)
    if not ok or not isinstance(receipt, dict):
        raise RuntimeError(f"{tool} {action} failed")
    return receipt


def advisory(worker, observer, identity, claim, body):
    request = dict(recipient_agent_identity_id="pilot-observer", text=body,
                   subject_ref=f"coordination:{claim}", idempotency_key=claim, ttl_days=1)
    sent = call(worker, "tachi_a2a", "send", **request)
    envelope = sent["envelope_id"]
    replay = call(worker, "tachi_a2a", "send", **request)
    if (not envelope or sent["kind"] != "coordination/v1" or sent["delivery"] != "created"
            or replay["envelope_id"] != envelope or replay["delivery"] != "replayed"):
        raise RuntimeError("advisory replay did not resolve to the original envelope")
    received = call(observer, "tachi_a2a", "receive")
    message, = received["messages"]
    if (received["grants_authority"] is not False or message["envelope_id"] != envelope
            or message["issuer_agent_identity_id"] != identity or message["body"] != body
            or message["recipient_agent_identity_id"] != "pilot-observer"
            or call(observer, "tachi_a2a", "receive")["messages"] != []):
        raise RuntimeError("expected exactly one delivery of the verified advisory")
    print(f"advisory {envelope} replayed and received once")


def atomic_write(path, data):
    temp = path.with_suffix(".tmp")
    with temp.open("wb") as stream:
        stream.write(data)
        stream.flush()
        os.fsync(stream.fileno())
    temp.replace(path)
    directory = os.open(path.parent, os.O_RDONLY)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)


def read_input(path, job):
    if not path.is_file():
        raise ValueError("expected a regular input file")
    with path.open("rb") as stream:
        payload = stream.read(MAX_BYTES + 1)
    validate_input(job, payload)
    return payload


def transition(worker, action, claim=None, version=-1, **params):
    if claim:
        params.update(claim_id=claim, transition_version=version)
    if action != "release":
        expiry = dt.datetime.now(dt.timezone.utc) + dt.timedelta(minutes=10 if action == "claim" else 11)
        params["lease_expires_at"] = expiry.strftime("%Y-%m-%dT%H:%M:%SZ")
    receipt = call(worker, "tachi_task", action, **params)
    if (receipt["status"] != "completed" or receipt["action"] != action or not receipt["claim_id"]
            or type(receipt["transition_version"]) is not int
            or (claim and receipt["claim_id"] != claim) or receipt["transition_version"] != version + 1
            or (action == "heartbeat" and receipt["lease_expires_at"] != params["lease_expires_at"])):
        raise RuntimeError(f"unexpected {action} receipt")
    print(f"{action} {receipt['claim_id']} v{version + 1}", flush=True)
    return receipt


def run(tachi, root, node, *, job=None, source=None, park=False, resume=False,
        project_root=None, hub=None):
    if (project_root is None) != (hub is None) or (project_root is None) == (tachi is None):
        raise ValueError("choose --tachi or both --project-root and --hub")
    os.environ["no_proxy"] = "127.0.0.1"
    # A caller in a Git hook may have exported its own index/worktree.
    for name in list(os.environ):
        if name.startswith("GIT_"):
            del os.environ[name]
    os.environ.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
    if not resume:
        root.mkdir(mode=0o700)
    info = root.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
        raise ValueError("expected a private, owner-only state directory")
    root = root.resolve()
    with (root / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        project = Project(project_root, hub) if project_root is not None else None
        return run_locked(tachi, root, node, job, source, park, resume, project)


def run_locked(tachi, root, node, job, source, park, resume, project):
    journal = root / "state.json"
    snapshot = root / "input.bin"
    output_path = root / "output.bin"
    repo = project.root if project else root / "repo"
    git = ["git", "-C", str(repo)]

    def save(phase, **values):
        state.update(phase=phase, **values)
        atomic_write(journal, json.dumps(state, sort_keys=True).encode())

    def head():
        return subprocess.check_output([*git, "rev-parse", "HEAD"], text=True).strip()

    if resume:
        state = json.loads(journal.read_bytes())
        manifest = state["manifest"]
        job = manifest["job"]
        if ("project" in state) != bool(project):
            raise RuntimeError("cannot change Hub mode on resume")
        if state["phase"] not in ("submitted", "terminal", "acked"):
            raise RuntimeError("ambiguous completion: manual reconciliation required")
    else:
        state = {}
        if project:
            state["input"] = project.resolve_input(source)
            source = repo / state["input"]

    grant = load_node(node, job)
    identity = "edge-" + grant["node"]
    host = grant["host"]
    streaming = job in FILE_JOBS
    if streaming:
        if not resume:
            snapshot_file(source, snapshot)
        digest, _ = file_digest(snapshot)
    else:
        payload = read_input(snapshot if resume else source, job)
        digest = hashlib.sha256(payload).hexdigest()
        if not resume:
            atomic_write(snapshot, payload)
    if not resume and not project:
        make_fixture_repo(root)
        subprocess.run([*git, "remote", "set-url", "origin", "https://example.invalid/pilot/edge.git"],
                       check=True)
        (repo / "README.md").write_text(f"{job} sha256:{digest}\n")
        subprocess.run([*git, "-c", "user.name=edge", "-c", "user.email=edge@invalid",
                        "commit", "-qm", "Bind Edge input", "--", "README.md"], check=True)

    def build_manifest(initial, claim, job_id):
        if streaming:
            return make_file_manifest(grant, job, snapshot, initial, claim, job_id)
        return make_manifest(grant, job, payload, initial, claim, job_id)

    def check_project():
        if project.binding() != state["project"]:
            raise RuntimeError("changed project binding")
        project.check_input(state["input"], digest)

    def guard():
        if project:
            check_project()
        expected = build_manifest(head(), manifest["claim_id"], manifest["job_id"])
        if (load_node(node, job) != grant or expected != manifest or manifest["input_sha256"] != digest
                or (not streaming and read_input(snapshot, job) != payload)
                or type(manifest["byte_size"]) is not int or type(manifest["transition_version"]) is not int):
            raise RuntimeError("changed grant, input, HEAD or manifest")
        version = {"submitted": 1, "completing": 2, "terminal": 3, "acked": 3}[state["phase"]]
        renewals = state.get("renewals", 0)
        if (type(renewals) is not int or not 0 <= renewals <= MAX_RENEWALS or (renewals and not streaming)
                or type(state["version"]) is not int or state["version"] != version + renewals):
            raise RuntimeError("unexpected Edge claim version")
        if state["phase"] in ("submitted", "completing"):
            lease = dt.datetime.strptime(state["lease"], "%Y-%m-%dT%H:%M:%SZ")
            remaining = lease.replace(tzinfo=dt.timezone.utc) - dt.datetime.now(dt.timezone.utc)
            if remaining <= dt.timedelta(0):
                raise RuntimeError("stale Edge claim")
            return remaining

    @contextmanager
    def hub(*, reopen):
        if project:
            yield project.connect
            return
        daemon = Daemon(tachi, root, free_port(), reopen=reopen)
        daemon.env["TACHI_DAEMON_IDLE_TIMEOUT_SECS"] = "10"

        def connect(agent):
            return McpSession(daemon.url, {"X-Tachi-Workspace-Root": str(repo),
                                           "X-Tachi-Agent-Identity": agent})

        try:
            daemon.start()
            yield connect
        finally:
            daemon.stop()

    def renew():
        with hub(reopen=True) as connect:
            worker = connect(identity)
            guard()
            beat = transition(worker, "heartbeat", manifest["claim_id"], state["version"])
            save("submitted", version=beat["transition_version"], lease=beat["lease_expires_at"],
                 renewals=state.get("renewals", 0) + 1)

    # The private Hub must not hold the singleton lock across SSH. If the
    # controller dies waiting for the worker, a new controller can resume.
    if resume and project:
        project.connect(identity)
    if not resume:
        with hub(reopen=False) as connect:
            worker = connect(identity)
            scope = dict(claim_scope=["README.md"])
            if project:
                state["project"] = project.binding()
                check_project()
                scope = dict(claim_scope=[state["input"]], worktree_path=str(repo))
            initial = head()
            claim = transition(worker, "claim", claim_role="verifier", claim_mode="read_only",
                               expected_head=initial, **scope)["claim_id"]
            beat = transition(worker, "heartbeat", claim, 0)
        manifest = build_manifest(initial, claim, uuid.uuid4().hex)
        # Once journaled, only fetch is safe, even when submit loses its response.
        save("submitted", manifest=manifest, version=1, lease=beat["lease_expires_at"])
        guard()
        if streaming:
            submit_file(host, manifest, snapshot)
        else:
            submit(host, manifest, payload)
        if park:
            print(f"job_id={manifest['job_id']} status=parked v1")
            return 0

    if state["phase"] == "submitted":
        remaining = guard()
        claim = manifest["claim_id"]
        if streaming:
            while state.get("renewals", 0) < MAX_RENEWALS:
                # Budget 480s for transfer, 60s for the worker and 60s for verification.
                if remaining > dt.timedelta(seconds=600):
                    receipt = fetch_file(host, manifest, output_path, wait_seconds=60)
                    if receipt is not None:
                        break
                renew()
                remaining = guard()
            else:
                raise RuntimeError("Edge wait limit reached. Inspect remote job state before recovery")
            verify_file_result(manifest, snapshot, receipt, output_path)
        else:
            receipt = fetch(host, manifest)
            output = verify_result(manifest, payload, receipt)
            atomic_write(output_path, output)
        with hub(reopen=True) as connect:
            worker = connect(identity)
            guard()
            beat = transition(worker, "heartbeat", claim, state["version"])
            # A lost complete response must never cause another eval write.
            save("completing", version=beat["transition_version"], lease=beat["lease_expires_at"])
            atomic_write(root / "receipt.json", json.dumps(receipt, sort_keys=True).encode())
            guard()
            task = "edge-" + manifest["job_id"]
            refs = [claim, f"sha256:{digest}", f"bytes:{manifest['byte_size']}",
                    "output-sha256:" + receipt["output_sha256"], f"exit:{receipt['exit_code']}",
                    "head:" + manifest["head"], "node:" + grant["node"], "image:" + grant["image"]]
            destination = {}
            if project:
                destination["project"] = state["project"]["project"]
                refs.extend(["project:" + state["project"]["project"], "input:" + state["input"]])
            outcome = "failure" if receipt["exit_code"] else "success"
            status = "rejected" if receipt["exit_code"] else "verified"
            done = call(worker, "tachi_task", "complete", task_id=task, task=f"Verify Docker Edge {job}",
                        agent=identity, outcome=outcome, format="full", evidence_refs=refs,
                        tests_run=[f"Hub verified {job} receipt and output"], **destination)
            if (done["recorded"] is not True or not done["eval_entry"]["id"] or done["outcome"] != outcome
                    or done["task_id"] != task or done["evidence_refs"] != refs):
                raise RuntimeError("completion missing verified evidence")
            if project:
                target = done["eval_entry"]["read_target"]
                if target["scope"] != "project" or target["project"] != state["project"]["project"]:
                    raise RuntimeError("completion recorded outside the bound project")
            eval_id = done["eval_entry"]["id"]
            print(f"complete {task} eval={eval_id} {outcome} {' '.join(refs)}")
            released = transition(worker, "release", claim, state["version"])
            if not project:
                advisory(worker, connect("pilot-observer"), identity, claim,
                         f"Advisory: {task} {status}. {' '.join(refs)}")
            save("terminal", version=released["transition_version"], status=status, eval_id=eval_id)

    guard()
    receipt = json.loads((root / "receipt.json").read_bytes())
    if streaming:
        verify_file_result(manifest, snapshot, receipt, output_path)
    elif output_path.read_bytes() != verify_result(manifest, payload, receipt):
        raise RuntimeError("terminal output mismatch")
    status = "rejected" if receipt["exit_code"] else "verified"
    if not state["eval_id"] or status != state["status"]:
        raise RuntimeError("terminal state mismatch")
    if state["phase"] == "terminal":
        if streaming:
            ack_file(host, manifest)
        else:
            acknowledge(host, manifest)
        save("acked")
    print(f"job_id={manifest['job_id']} status={status} v{state['version']} ack=confirmed")
    return int(status == "rejected")


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--tachi", type=Path)
    mode.add_argument("--project-root", type=Path)
    parser.add_argument("--hub")
    parser.add_argument("--state", type=Path, required=True)
    parser.add_argument("--node", type=Path, required=True)
    parser.add_argument("--job", choices=JOBS)
    parser.add_argument("--input", type=Path)
    parser.add_argument("--resume", action="store_true")
    parser.add_argument("--park", action="store_true")
    args = parser.parse_args()
    if (args.project_root is None) != (args.hub is None):
        parser.error("--project-root and --hub are required together")
    if args.tachi and (not args.tachi.is_absolute() or not args.tachi.is_file()):
        parser.error("--tachi must name an absolute binary path")
    if args.resume and (args.job or args.input or args.park):
        parser.error("--resume cannot be combined with --job, --input or --park")
    if not args.resume and not (args.job and args.input):
        parser.error("a new job requires --job and --input")
    try:
        return run(args.tachi, args.state, args.node, job=args.job, source=args.input,
                   park=args.park, resume=args.resume, project_root=args.project_root, hub=args.hub)
    except FileJobFailed as error:
        print(f"Edge worker reported terminal failure for {error}. No automatic resubmission.", file=sys.stderr)
        return 2
    except (OSError, RuntimeError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        print(f"Edge job stopped: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
