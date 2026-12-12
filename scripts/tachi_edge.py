#!/usr/bin/env python3
"""Run one bounded Edge job from a private Mac Hub, or recover its receipt."""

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
from tachi_edge_jobs import JOBS, MAX_BYTES, load_node, make_manifest, validate_input, verify_result


def call(session, tool, action, **params):
    ok, receipt, raw = session.call(tool, action=action, **params)
    if not ok or not isinstance(receipt, dict):
        raise RuntimeError(f"{tool} {action} failed: {raw[:512]}")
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
        expiry = dt.datetime.now(dt.timezone.utc) + dt.timedelta(minutes=11 + version)
        params["lease_expires_at"] = expiry.strftime("%Y-%m-%dT%H:%M:%SZ")
    receipt = call(worker, "tachi_task", action, **params)
    if (receipt["status"] != "completed" or receipt["action"] != action or not receipt["claim_id"]
            or type(receipt["transition_version"]) is not int
            or (claim and receipt["claim_id"] != claim) or receipt["transition_version"] != version + 1
            or (action == "heartbeat" and receipt["lease_expires_at"] != params["lease_expires_at"])):
        raise RuntimeError(f"unexpected {action} receipt")
    print(f"{action} {receipt['claim_id']} v{version + 1}", flush=True)
    return receipt


def run(tachi, root, node, *, job=None, source=None, park=False, resume=False):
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
        return run_locked(tachi, root, node, job, source, park, resume)


def run_locked(tachi, root, node, job, source, park, resume):
    journal = root / "state.json"
    snapshot = root / "input.bin"
    repo = root / "repo"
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
        payload = read_input(snapshot, job)
        if state["phase"] not in ("submitted", "terminal", "acked"):
            raise RuntimeError("ambiguous completion: manual reconciliation required")
    else:
        state = {}
        payload = read_input(source, job)

    grant = load_node(node, job)
    identity = "edge-" + grant["node"]
    host = grant["host"]
    digest = hashlib.sha256(payload).hexdigest()
    if not resume:
        atomic_write(snapshot, payload)
        make_fixture_repo(root)
        subprocess.run([*git, "remote", "set-url", "origin", "https://example.invalid/pilot/edge.git"],
                       check=True)
        (repo / "README.md").write_text(f"{job} sha256:{digest}\n")
        subprocess.run([*git, "-c", "user.name=edge", "-c", "user.email=edge@invalid",
                        "commit", "-qm", "Bind Edge input", "--", "README.md"], check=True)

    def guard():
        expected = make_manifest(grant, job, payload, head(), manifest["claim_id"], manifest["job_id"])
        if (load_node(node, job) != grant or read_input(snapshot, job) != payload or expected != manifest
                or type(manifest["byte_size"]) is not int or type(manifest["transition_version"]) is not int):
            raise RuntimeError("changed grant, input, HEAD or manifest")
        version = {"submitted": 1, "completing": 2, "terminal": 3, "acked": 3}[state["phase"]]
        if type(state["version"]) is not int or state["version"] != version:
            raise RuntimeError("unexpected Edge claim version")
        if version < 3:
            lease = dt.datetime.strptime(state["lease"], "%Y-%m-%dT%H:%M:%SZ")
            if dt.datetime.now(dt.timezone.utc) >= lease.replace(tzinfo=dt.timezone.utc):
                raise RuntimeError("stale Edge claim")

    @contextmanager
    def hub(*, reopen):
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

    # The private Hub must not hold the singleton lock across SSH. If the
    # controller dies waiting for the worker, a new controller can resume.
    if not resume:
        with hub(reopen=False) as connect:
            worker = connect(identity)
            initial = head()
            claim = transition(worker, "claim", claim_scope=["README.md"], claim_role="verifier",
                               claim_mode="read_only", expected_head=initial)["claim_id"]
            beat = transition(worker, "heartbeat", claim, 0)
        manifest = make_manifest(grant, job, payload, initial, claim, uuid.uuid4().hex)
        # Once journaled, only fetch is safe, even when submit loses its response.
        save("submitted", manifest=manifest, version=1, lease=beat["lease_expires_at"])
        guard()
        submit(host, manifest, payload)
        if park:
            print(f"job_id={manifest['job_id']} status=parked v1")
            return 0

    if state["phase"] == "submitted":
        guard()
        receipt = fetch(host, manifest)
        output = verify_result(manifest, payload, receipt)
        guard()
        with hub(reopen=True) as connect:
            worker = connect(identity)
            guard()
            claim = manifest["claim_id"]
            beat = transition(worker, "heartbeat", claim, 1)
            # A lost complete response must never cause another eval write.
            save("completing", version=2, lease=beat["lease_expires_at"])
            atomic_write(root / "output.bin", output)
            atomic_write(root / "receipt.json", json.dumps(receipt, sort_keys=True).encode())
            guard()
            task = "edge-" + manifest["job_id"]
            refs = [claim, f"sha256:{digest}", f"bytes:{len(payload)}",
                    "output-sha256:" + hashlib.sha256(output).hexdigest(), f"exit:{receipt['exit_code']}"]
            outcome = "failure" if receipt["exit_code"] else "success"
            status = "rejected" if receipt["exit_code"] else "verified"
            done = call(worker, "tachi_task", "complete", task_id=task, task=f"Verify Docker Edge {job}",
                        agent=identity, outcome=outcome, format="full", evidence_refs=refs,
                        tests_run=[f"Hub verified {job} receipt and output"])
            if (done["recorded"] is not True or not done["eval_entry"]["id"] or done["outcome"] != outcome
                    or done["task_id"] != task or done["evidence_refs"] != refs):
                raise RuntimeError("completion missing verified evidence")
            eval_id = done["eval_entry"]["id"]
            print(f"complete {task} eval={eval_id} {outcome} {' '.join(refs)}")
            transition(worker, "release", claim, 2)
            advisory(worker, connect("pilot-observer"), identity, claim,
                     f"Advisory: {task} {status}. {' '.join(refs)}")
            save("terminal", version=3, status=status, eval_id=eval_id)

    guard()
    receipt = json.loads((root / "receipt.json").read_bytes())
    output = verify_result(manifest, payload, receipt)
    status = "rejected" if receipt["exit_code"] else "verified"
    if (not state["eval_id"] or status != state["status"]
            or (root / "output.bin").read_bytes() != output):
        raise RuntimeError("terminal state or output mismatch")
    if state["phase"] == "terminal":
        acknowledge(host, manifest)
        save("acked")
    print(f"job_id={manifest['job_id']} status={status} v3 ack=confirmed")
    return int(status == "rejected")


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--tachi", type=Path, required=True)
    parser.add_argument("--state", type=Path, required=True)
    parser.add_argument("--node", type=Path, required=True)
    parser.add_argument("--job", choices=JOBS)
    parser.add_argument("--input", type=Path)
    parser.add_argument("--resume", action="store_true")
    parser.add_argument("--park", action="store_true")
    args = parser.parse_args()
    if not args.tachi.is_absolute() or not args.tachi.is_file():
        parser.error("--tachi must name an absolute binary path")
    if args.resume and (args.job or args.input or args.park):
        parser.error("--resume only accepts --state, --node and --tachi")
    if not args.resume and not (args.job and args.input):
        parser.error("a new job requires --job and --input")
    try:
        return run(args.tachi, args.state, args.node, job=args.job, source=args.input,
                   park=args.park, resume=args.resume)
    except (OSError, RuntimeError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        print(f"Edge job stopped: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
