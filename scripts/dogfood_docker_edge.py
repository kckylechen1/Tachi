#!/usr/bin/env python3
"""Opt-in Docker Edge checksum drill. Only the Mac speaks MCP."""

import argparse
import datetime as dt
import hashlib
import os
import subprocess
import tempfile
from pathlib import Path

from dogfood_e2e import Daemon, McpSession, free_port, make_fixture_repo
from dogfood_edge_transport import run_edge


def call(session, tool, action, **params):
    ok, receipt, raw = session.call(tool, action=action, **params)
    if not ok or not isinstance(receipt, dict):
        raise RuntimeError(f"{tool} {action} failed: {raw[:512]}")
    return receipt


def advisory(worker, observer, claim, body):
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
            or message["issuer_agent_identity_id"] != "pilot-verifier" or message["body"] != body
            or message["recipient_agent_identity_id"] != "pilot-observer"
            or call(observer, "tachi_a2a", "receive")["messages"] != []):
        raise RuntimeError("expected exactly one delivery of the verified advisory")
    print(f"advisory {envelope} replayed and received once")


def drill(daemon, repo, host, image):
    def connect(identity):
        return McpSession(daemon.url, {"X-Tachi-Workspace-Root": str(repo),
                                      "X-Tachi-Agent-Identity": identity})

    def head():
        return subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()

    worker, observer = connect("pilot-verifier"), connect("pilot-observer")
    expected_head = head()
    payload = os.urandom(16384)
    digest = hashlib.sha256(payload).hexdigest()
    task = f"edge-{digest[:24]}"
    claim, version, lease = None, -1, None

    def transition(action, **params):
        nonlocal claim, version, lease
        if claim:
            params.update(claim_id=claim, transition_version=version)
        if action != "release":
            lease = dt.datetime.now(dt.timezone.utc).replace(microsecond=0) + dt.timedelta(minutes=11 + version)
            params["lease_expires_at"] = lease.strftime("%Y-%m-%dT%H:%M:%SZ")
        receipt = call(worker, "tachi_task", action, **params)
        if (receipt["status"] != "completed" or receipt["action"] != action or not receipt["claim_id"]
                or (claim and receipt["claim_id"] != claim) or receipt["transition_version"] != version + 1
                or (action == "heartbeat" and receipt["lease_expires_at"] != params["lease_expires_at"])):
            raise RuntimeError(f"unexpected {action} receipt")
        claim, version = receipt["claim_id"], receipt["transition_version"]
        print(f"{action} {claim} v{version}", flush=True)

    def on_claim():
        if version != -1:
            raise RuntimeError("duplicate claim")
        transition("claim", claim_scope=["README.md"], claim_role="verifier",
                   claim_mode="read_only", expected_head=expected_head)

    def on_heartbeat():
        if version != 0:
            raise RuntimeError("unexpected heartbeat")
        transition("heartbeat")

    def on_result(result):
        if result != {"sha256": digest, "byte_size": len(payload)} or type(result["byte_size"]) is not int:
            raise RuntimeError("Edge result does not match Hub payload")
        if version != 1 or dt.datetime.now(dt.timezone.utc) >= lease or head() != expected_head:
            raise RuntimeError("stale or unexpected Edge result")
        transition("heartbeat")  # Recheck claim ownership after SSH recovery.
        refs = [claim, f"sha256:{digest}", f"bytes:{len(payload)}"]
        done = call(worker, "tachi_task", "complete", task_id=task, task="Verify Docker Edge checksum",
                    agent="pilot-verifier", outcome="success", format="full", evidence_refs=refs,
                    tests_run=["Hub recomputed SHA-256 and byte size"])
        if (done["recorded"] is not True or not done["eval_entry"]["id"] or done["outcome"] != "success"
                or done["task_id"] != task or done["evidence_refs"] != refs):
            raise RuntimeError("completion missing verified evidence")
        print(f"complete {task} eval={done['eval_entry']['id']} {' '.join(refs)}")
        transition("release")
        advisory(worker, observer, claim, f"Advisory: {task} verified. {' '.join(refs)}")

    run_edge(host, image, payload, on_claim, on_heartbeat, on_result)
    if version != 3:
        raise RuntimeError("incomplete Edge drill")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tachi", type=Path, required=True)
    parser.add_argument("--ssh-host", required=True)
    parser.add_argument("--image", required=True)
    args = parser.parse_args()
    os.environ["no_proxy"] = "127.0.0.1"
    with tempfile.TemporaryDirectory(prefix="tachi-edge-") as directory:
        root = Path(directory).resolve()
        repo = make_fixture_repo(root)
        subprocess.run(["git", "-C", str(repo), "remote", "set-url", "origin",
                        "https://example.invalid/pilot/edge.git"], check=True)
        daemon = Daemon(args.tachi.resolve(strict=True), root, free_port())
        try:
            daemon.start()
            drill(daemon, repo, args.ssh_host, args.image)
        finally:
            daemon.stop()


if __name__ == "__main__":
    main()
