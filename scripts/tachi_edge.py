#!/usr/bin/env python3
"""Prepare, run or reconcile a bounded Edge job from a private or project Mac Hub."""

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
    _unique_fields, job_facts, snapshot_file, validate_input, verify_file_result, verify_result,
)
from tachi_edge_project import Project
from tachi_edge_stream import FileJobFailed, ack_file, fetch_file, submit_file


MAX_RENEWALS = 60  # Shared by pending waits and pre-fetch renewals across resumes.
FILE_FETCH_BUDGET = dt.timedelta(seconds=600)  # 480s transfer, 60s worker, 60s verification.
MAX_DECLARATION_BYTES = 4096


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


def check_version(state, streaming):
    version = {"submitted": 1, "completing": 2, "terminal": 3, "acked": 3}[state["phase"]]
    renewals = state.get("renewals", 0)
    if (type(renewals) is not int or not 0 <= renewals <= MAX_RENEWALS or (renewals and not streaming)
            or type(state["version"]) is not int or state["version"] != version + renewals):
        raise RuntimeError("unexpected Edge claim version")


def lease_remaining(state):
    lease = dt.datetime.strptime(state["lease"], "%Y-%m-%dT%H:%M:%SZ")
    return lease.replace(tzinfo=dt.timezone.utc) - dt.datetime.now(dt.timezone.utc)


def check_result(state, source, output_path, receipt):
    manifest = state["manifest"]
    if manifest["job"] in FILE_JOBS:
        verify_file_result(manifest, source, receipt, output_path)
    elif (output_path.stat().st_size > MAX_BYTES
          or output_path.read_bytes() != verify_result(manifest, source, receipt)):
        raise RuntimeError("terminal output mismatch")
    status = "rejected" if receipt["exit_code"] else "verified"
    if state["phase"] in ("terminal", "acked") and (not state["eval_id"] or status != state["status"]):
        raise RuntimeError("terminal state mismatch")
    return status


def checkout_head(repo):
    return subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"],
                                   stderr=subprocess.PIPE, text=True).strip()


def declaration(manifest, relative, expect):
    # Only project-relative input and job facts cross this boundary. Never
    # obtain paths, node grants or execution parameters from the other agent.
    fields = ("job", "node", "image", "head", "input_sha256", "byte_size")
    record = {key: manifest[key] for key in fields}
    record.update(schema="tachi.edge.declaration.v1", input=relative)
    line = json.dumps(record, sort_keys=True, separators=(",", ":"))
    if len(line) + 1 > MAX_DECLARATION_BYTES:  # ASCII JSON and trailing LF
        raise ValueError("Edge declaration exceeds 4096 bytes")
    if expect is not None:
        if not stat.S_ISREG(expect.lstat().st_mode):
            raise ValueError("expected a regular Edge declaration file")
        with expect.open("rb") as stream:
            raw = stream.read(MAX_DECLARATION_BYTES + 1)
        if len(raw) > MAX_DECLARATION_BYTES:
            raise ValueError("oversized Edge declaration")
        try:
            other = json.loads(raw.decode("utf-8"), object_pairs_hook=_unique_fields)
        except RecursionError as error:
            raise ValueError("invalid Edge declaration") from error
        if other != record or type(other["byte_size"]) is not int:
            raise ValueError("Edge declaration does not match the local job")
    return line


def check_grant(node, job, grant):
    if load_node(node, job) != grant:
        raise RuntimeError("changed Edge grant")


def local_facts(project, node, job, source):
    grant = load_node(node, job)
    relative = project.resolve_input(source)
    source = project.root / relative
    head = checkout_head(project.root)
    if job in FILE_JOBS:
        digest, size = file_digest(source)
    else:
        payload = read_input(source, job)
        digest, size = hashlib.sha256(payload).hexdigest(), len(payload)
    check_grant(node, job, grant)
    return dict(job_facts(grant, job, head, digest, size), input=relative)


def reconcile_local(root, node, project, expect=None):
    # Inspect only a stopped controller's existing files. A submitted journal
    # precedes the SSH request and cannot prove the worker even started.
    def present(path):
        try:
            info = path.lstat()
        except FileNotFoundError:
            return False
        if not stat.S_ISREG(info.st_mode):
            raise ValueError("expected a regular journal artifact")
        return True

    def document(name):
        path = root / name
        if not present(path) or path.stat().st_size > 2 * MAX_BYTES:
            raise ValueError("missing or oversized Edge document")
        return json.loads(path.read_bytes(), object_pairs_hook=_unique_fields)

    state = document("state.json")
    phase = state["phase"]
    terminal = phase in ("terminal", "acked")
    fields = {"phase", "manifest", "version", "lease"}
    if terminal:
        fields.update(("status", "eval_id"))
        if not isinstance(state["eval_id"], str) or not state["eval_id"].strip():
            raise ValueError("missing recorded evaluation")
    if project:
        fields.update(("project", "input"))
        binding = state["project"]
        if (binding["root"] != str(project.root) or binding["hub"] != project.hub
                or Path(binding["database"]).resolve() != project.root / ".tachi/tachi-memory.db"
                or not Path(binding["global_path"]).is_absolute()
                or not isinstance(binding["project"], str) or not binding["project"]):
            raise ValueError("invalid recorded project binding")
    if set(state) - {"renewals"} != fields:
        raise ValueError("unexpected journal fields")
    manifest = state["manifest"]
    job = manifest["job"]
    streaming = job in FILE_JOBS
    check_version(state, streaming)
    snapshot = root / "input.bin"
    if not present(snapshot):
        raise ValueError("missing snapshot")
    repo = project.root if project else root / "repo"
    head = checkout_head(repo)
    build = make_file_manifest if streaming else make_manifest
    source = snapshot if streaming else read_input(snapshot, job)
    grant = load_node(node, job)
    expected = build(grant, job, source, head, manifest["claim_id"], manifest["job_id"])
    if (manifest != expected or type(manifest["byte_size"]) is not int
            or type(manifest["transition_version"]) is not int):
        raise ValueError("changed submission")
    if project:
        project.check_input(state["input"], expected["input_sha256"])
    if expect is not None:
        if not project:
            raise ValueError("declarations require a project job")
        declaration(expected, state["input"], expect)

    output = root / "output.bin"
    evidence = "output_only" if present(output) else "none"
    if phase == "completing" and evidence == "none":
        raise ValueError("missing output before completion")
    result = None
    if terminal or present(root / "receipt.json"):
        if phase == "submitted" or evidence == "none":
            raise ValueError("inconsistent receipt")
        receipt = document("receipt.json")
        status = check_result(state, source, output, receipt)
        evidence = "receipt_and_output_verified"
        result = dict(status=status, output_sha256=receipt["output_sha256"], exit_code=receipt["exit_code"])

    check_grant(node, job, grant)
    remaining = lease_remaining(state)
    expired = remaining <= dt.timedelta(0)
    renewals = state.get("renewals", 0)
    # The fetch loop tests its renewal limit again after a pre-fetch heartbeat.
    needs_renewal = streaming and remaining <= FILE_FETCH_BUDGET
    if terminal:
        step = "resume_ack" if phase == "terminal" else "none"
    elif phase == "completing" or expired or renewals + int(needs_renewal) >= MAX_RENEWALS:
        step = "manual_reconciliation"
    else:
        step = "resume_original"
    return dict(schema="tachi.edge.reconciliation.v1", local="consistent", remote="unknown",
                hub="unchecked", phase=phase, job=job, job_id=manifest["job_id"], node=manifest["node"],
                claim_id=manifest["claim_id"], version=state["version"], renewals=renewals,
                recorded_eval_id=state.get("eval_id"),
                lease_expires_at=state["lease"], lease_expired=expired, head=head,
                input_sha256=manifest["input_sha256"], evidence=evidence, result=result, next_step=step,
                **({"expectation": "matched"} if expect is not None else {}))


def run(tachi, root, node, *, job=None, source=None, park=False, resume=False,
        project_root=None, hub=None, reconcile=False, prepare=False, expect=None,
        require_declaration=None):
    if (project_root is None) != (hub is None) or (project_root is None) == (tachi is None):
        raise ValueError("choose --tachi or both --project-root and --hub")
    if expect is not None and (project_root is None or not (prepare or reconcile)):
        raise ValueError("--expect requires a project --prepare or --reconcile")
    if require_declaration is not None and (
            project_root is None or resume or reconcile or prepare or expect is not None
            or root is None or not job or not source):
        raise ValueError("--require-declaration requires a new project job")
    os.environ["no_proxy"] = "127.0.0.1"
    # A caller in a Git hook may have exported its own index/worktree.
    for name in list(os.environ):
        if name.startswith("GIT_"):
            del os.environ[name]
    os.environ.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
    if prepare and (project_root is None or root is not None or park or resume or reconcile
                    or not job or not source):
        raise ValueError("expected an offline project job without state")
    project = pin = None
    if prepare or require_declaration is not None:
        project = Project(project_root, hub)
        pin = local_facts(project, node, job, source)
        line = declaration(pin, pin["input"], expect if prepare else require_declaration)
        if prepare:
            print(line)
            return 0
    if not resume and not reconcile:
        root.mkdir(mode=0o700)
    info = root.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
        raise ValueError("expected a private, owner-only state directory")
    root = root.resolve()
    lock_path = root / "lock"
    if reconcile and not stat.S_ISREG(lock_path.lstat().st_mode):
        raise ValueError("expected an existing controller lock")
    with lock_path.open("r" if reconcile else "a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if project is None and project_root is not None:
            project = Project(project_root, hub)
        if reconcile:
            print(json.dumps(reconcile_local(root, node, project, expect), sort_keys=True))
            return 0
        return run_locked(tachi, root, node, job, source, park, resume, project, pin)


def run_locked(tachi, root, node, job, source, park, resume, project, pin):
    journal = root / "state.json"
    snapshot = root / "input.bin"
    output_path = root / "output.bin"
    repo = project.root if project else root / "repo"
    git = ["git", "-C", str(repo)]

    def save(phase, **values):
        state.update(phase=phase, **values)
        atomic_write(journal, json.dumps(state, sort_keys=True).encode())

    requested_source = source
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
    if resume and any(manifest[key] != value for key, value in grant.items()):
        raise RuntimeError("changed Edge grant since submission")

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

    def check_pin():
        snapshot_digest, size = file_digest(snapshot) if streaming else file_digest(snapshot, MAX_BYTES)
        current = job_facts(grant, job, checkout_head(repo), snapshot_digest, size)
        if (dict(current, input=state["input"]) != pin or digest != snapshot_digest
                or project.resolve_input(requested_source) != state["input"]):
            raise RuntimeError("changed project job since declaration check")
        return pin["head"]

    def guard():
        if project:
            check_project()
        expected = build_manifest(checkout_head(repo), manifest["claim_id"], manifest["job_id"])
        if (expected != manifest or manifest["input_sha256"] != digest
                or (not streaming and read_input(snapshot, job) != payload)
                or type(manifest["byte_size"]) is not int or type(manifest["transition_version"]) is not int):
            raise RuntimeError("changed grant, input, HEAD or manifest")
        check_version(state, streaming)
        check_grant(node, job, grant)
        if state["phase"] in ("submitted", "completing"):
            remaining = lease_remaining(state)
            if remaining <= dt.timedelta(0):
                raise RuntimeError("stale Edge claim")
            return remaining

    @contextmanager
    def hub(*, reopen):
        check_grant(node, job, grant)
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
            check_grant(node, job, grant)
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
        check_grant(node, job, grant)
        project.connect(identity)
    if not resume:
        if pin is not None:
            project.check_input(state["input"], digest)
            check_pin()
        with hub(reopen=False) as connect:
            worker = connect(identity)
            scope = dict(claim_scope=["README.md"])
            if project:
                state["project"] = project.binding()
                check_project()
                scope = dict(claim_scope=[state["input"]], worktree_path=str(repo))
            initial = check_pin() if pin is not None else checkout_head(repo)
            check_grant(node, job, grant)
            claim = transition(worker, "claim", claim_role="verifier", claim_mode="read_only",
                               expected_head=initial, **scope)["claim_id"]
            check_grant(node, job, grant)
            beat = transition(worker, "heartbeat", claim, 0)
        manifest = build_manifest(initial, claim, uuid.uuid4().hex)
        # Streaming manifests re-read the snapshot after the claim and heartbeat.
        if pin is not None and not pin.items() <= dict(manifest, input=state["input"]).items():
            raise RuntimeError("manifest differs from the pinned project job")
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
                if remaining > FILE_FETCH_BUDGET:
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
            # Persist terminal before non-authoritative advisory messaging so a
            # failed advisory never strands a released Hub claim in `completing`.
            save("terminal", version=released["transition_version"], status=status, eval_id=eval_id)
            if not project:
                advisory(worker, connect("pilot-observer"), identity, claim,
                         f"Advisory: {task} {status}. {' '.join(refs)}")

    guard()
    receipt = json.loads((root / "receipt.json").read_bytes())
    status = check_result(state, snapshot if streaming else payload, output_path, receipt)
    if state["phase"] == "terminal":
        check_grant(node, job, grant)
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
    parser.add_argument("--state", type=Path, help="private state directory (omit for --prepare)")
    parser.add_argument("--node", type=Path, required=True)
    parser.add_argument("--job", choices=JOBS)
    parser.add_argument("--input", type=Path)
    recovery = parser.add_mutually_exclusive_group()
    recovery.add_argument("--resume", action="store_true")
    recovery.add_argument("--reconcile", action="store_true", help="check local evidence offline and emit JSON")
    recovery.add_argument("--prepare", action="store_true", help="print an offline project job declaration")
    parser.add_argument("--expect", type=Path, help="compare a local declaration during --prepare or --reconcile")
    parser.add_argument("--require-declaration", type=Path, metavar="FILE",
                        help="require a matching local declaration for a new project job")
    parser.add_argument("--park", action="store_true")
    args = parser.parse_args()
    if (args.project_root is None) != (args.hub is None):
        parser.error("--project-root and --hub are required together")
    if args.tachi and (not args.tachi.is_absolute() or not args.tachi.is_file()):
        parser.error("--tachi must name an absolute binary path")
    if args.prepare and (not args.project_root or args.state or args.park):
        parser.error("--prepare requires project mode without --state or --park")
    if not args.prepare and not args.state:
        parser.error("--state is required except for --prepare")
    if args.require_declaration and (not args.project_root or args.resume or args.reconcile
                                     or args.prepare or args.expect):
        parser.error("--require-declaration requires a new project job")
    if args.expect and (not args.project_root or not (args.prepare or args.reconcile)):
        parser.error("--expect requires a project --prepare or --reconcile")
    if (args.resume or args.reconcile) and (args.job or args.input or args.park):
        parser.error("--resume and --reconcile cannot be combined with --job, --input or --park")
    if not (args.resume or args.reconcile) and not (args.job and args.input):
        parser.error("a new job requires --job and --input")
    try:
        return run(args.tachi, args.state, args.node, job=args.job, source=args.input,
                   park=args.park, resume=args.resume, reconcile=args.reconcile,
                   project_root=args.project_root, hub=args.hub, prepare=args.prepare, expect=args.expect,
                   require_declaration=args.require_declaration)
    except FileJobFailed as error:
        print(f"Edge worker reported terminal failure for {error}. No automatic resubmission.", file=sys.stderr)
        return 2
    except (OSError, RuntimeError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        if args.reconcile:
            print(json.dumps(dict(schema="tachi.edge.reconciliation.v1", local="unverified",
                                  remote="unknown", hub="unchecked", next_step="manual_reconciliation")))
            return 2
        print(f"Edge job stopped: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
