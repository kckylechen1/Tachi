"""Real TLS admission and revocation against an isolated remote gateway."""

from __future__ import annotations

import errno
import hashlib
import http.client
import json
import os
import shutil
import socket
import sqlite3
import ssl
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, closing
from datetime import datetime, timedelta, timezone
from functools import partial
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


def _private_text(path: Path, text: str) -> None:
    path.write_text(text)
    path.chmod(0o600)


def _run(ctx, daemon, label: str, command: list[str], data: bytes | None = None):
    try:
        return subprocess.run(command, input=data, capture_output=True, env=daemon.env,
                              cwd=daemon.home, timeout=30)
    except (OSError, subprocess.TimeoutExpired) as error:
        ctx.require(label, False, f"{type(error).__name__}: {error}")


def _output(result) -> str:
    return (result.stdout + result.stderr).decode(errors="replace")


def _origin_cli(ctx, daemon, config, mode, step, action, *args):
    # Check names are comparison keys across runs; keep temporary paths and UUIDs in evidence.
    label = f"{mode} CLI {action} for {step} succeeds"
    command = [str(daemon.tachi), "a2a", "remote", action, "--config", str(config), *args]
    result = _run(ctx, daemon, label, command)
    ctx.require(label, result.returncode == 0, {"command": command, "output": _output(result)})
    return json.loads(result.stdout)


def _pki(ctx, daemon, root: Path) -> tuple[Path, dict]:
    openssl = shutil.which("openssl", path=daemon.env["PATH"])
    ctx.require("openssl is available for ephemeral TLS certificates", openssl is not None,
                "uses the isolated daemon PATH")
    root.mkdir(mode=0o700)
    (root / "issued").mkdir(mode=0o700)
    _private_text(root / "index", "")
    _private_text(root / "serial", "1000\n")
    config = root / "ca.cnf"
    _private_text(config, f"""[req]
distinguished_name = dn
[dn]
CN = dogfood
[ca]
default_ca = local_ca
[local_ca]
database = {root / 'index'}
serial = {root / 'serial'}
new_certs_dir = {root / 'issued'}
certificate = {root / 'ca.pem'}
private_key = {root / 'ca.key'}
default_md = sha256
default_days = 2
policy = names
unique_subject = no
[names]
commonName = supplied
[root_ca]
basicConstraints = critical,CA:TRUE
keyUsage = critical,keyCertSign,cRLSign
subjectKeyIdentifier = hash
[server]
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature
extendedKeyUsage = serverAuth,clientAuth
subjectAltName = DNS:localhost,IP:127.0.0.1
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid,issuer
[client]
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature
extendedKeyUsage = clientAuth
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid,issuer
[origin]
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature
extendedKeyUsage = serverAuth,clientAuth
subjectAltName = DNS:localhost,IP:127.0.0.1
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid,issuer
""")

    def invoke(label, *args, data=None):
        result = _run(ctx, daemon, label, [openssl, *map(str, args)], data)
        if result.returncode:
            ctx.require(label, False, _output(result))
        return result.stdout

    invoke("create ephemeral CA", "req", "-x509", "-newkey", "rsa:2048", "-nodes",
           "-config", config, "-extensions", "root_ca", "-days", "2", "-sha256",
           "-subj", "/CN=Tachi Dogfood CA", "-keyout", root / "ca.key",
           "-out", root / "ca.pem")
    (root / "ca.key").chmod(0o600)
    (root / "ca.pem").chmod(0o644)
    leaves = {}
    for name in ("server", "cloud", "second", "unenrolled", "expired"):
        key, cert, csr = (root / f"{name}.{suffix}" for suffix in ("key", "pem", "csr"))
        invoke(f"create ephemeral {name} key", "req", "-new", "-newkey", "rsa:2048",
               "-nodes", "-config", config, "-subj", f"/CN=dogfood-{name}",
               "-keyout", key, "-out", csr)
        key.chmod(0o600)
        dates = ["-startdate", "20000101000000Z", "-enddate", "20010101000000Z"] \
            if name == "expired" else []
        invoke(f"sign ephemeral {name} certificate", "ca", "-batch", "-notext",
               "-config", config, "-extensions", "server" if name == "server" else "origin" if name == "cloud" else "client",
               "-in", csr, "-out", cert, *dates)
        cert.chmod(0o644)
        public = invoke(f"read {name} public key", "x509", "-in", cert, "-pubkey", "-noout")
        spki = invoke(f"encode {name} SPKI", "pkey", "-pubin", "-outform", "DER", data=public)
        leaves[name] = {"certificate": str(cert), "private_key": str(key),
                        "public_key_sha256": hashlib.sha256(spki).hexdigest()}
    return root / "ca.pem", leaves


def _client(ca: Path, port: int, leaf: dict | None = None):
    context = ssl.create_default_context(cafile=str(ca))
    context.minimum_version = context.maximum_version = ssl.TLSVersion.TLSv1_3
    context.set_alpn_protocols(["http/1.1"])
    if leaf is not None:
        context.load_cert_chain(leaf["certificate"], leaf["private_key"])
    return http.client.HTTPSConnection("localhost", port, context=context, timeout=5)


def _request(client, path="/health", headers=None, method="GET", body=None):
    client.request(method, path, body=body, headers=headers or {})
    response = client.getresponse()
    raw = response.read()
    try:
        payload = json.loads(raw)
    except ValueError:
        payload = raw.decode(errors="replace")
    return response.status, payload


def _refused(client):
    try:
        status, body = _request(client)
        return status in (401, 403), {"status": status, "body": body}
    except (ssl.SSLError, ConnectionResetError, BrokenPipeError, http.client.RemoteDisconnected) as error:
        return True, {"refusal": type(error).__name__, "detail": str(error)}
    except (OSError, http.client.HTTPException) as error:
        return False, {"unexpected_transport_failure": type(error).__name__, "detail": str(error)}


def _snapshot(db: Path) -> dict:
    with closing(sqlite3.connect(f"{db.as_uri()}?mode=ro", uri=True, timeout=5)) as conn:
        conn.execute("PRAGMA query_only=ON")
        conn.execute("BEGIN")
        return {table: conn.execute(f"SELECT * FROM {table} ORDER BY 1").fetchall() for table in (
            "identity_admissions", "identity_admission_verification_receipts",
            "identity_admission_verification_revocations",
        )}


def _wait_ready(ctx, daemon):
    deadline = time.monotonic() + 60
    while daemon.process.poll() is None and time.monotonic() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", daemon.port), timeout=1):
                return
        except OSError:
            time.sleep(0.05)
    ctx.require("remote gateway starts", False, daemon.log.read_text(errors="replace")[-4000:])


def _pin_endpoint(ca: Path, server_leaf: dict, port: int, payload: dict, *, presence=None):
    """A local TLS positive control counts HTTP only after a completed handshake."""
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.minimum_version = context.maximum_version = ssl.TLSVersion.TLSv1_3
    context.load_cert_chain(server_leaf["certificate"], server_leaf["private_key"])
    context.load_verify_locations(cafile=str(ca))
    context.verify_mode = ssl.CERT_REQUIRED
    count = {"requests": 0}

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            count["requests"] += 1
            self.reply(payload)

        def do_POST(self):
            if self.path != "/presence" or presence is None:
                self.send_error(404)
                return
            count["posts"] = count.get("posts", 0) + 1
            self.reply(presence(json.loads(self.rfile.read(int(self.headers["Content-Length"])))))

        def reply(self, data):
            body = json.dumps(data).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args):
            pass

    class Server(ThreadingHTTPServer):
        def get_request(self):
            raw, address = super().get_request()
            raw.settimeout(5)
            try:
                return context.wrap_socket(raw, server_side=True), address
            except Exception:
                raw.close()
                raise

    server = Server(("127.0.0.1", port), Handler)
    thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
    thread.start()
    return server, thread, count


_DELEGATION = "urn:tachi:a2a:ext:delegation:v1"
_PROVENANCE = "urn:tachi:a2a:ext:provenance-receipt:v1"
_RPC_HEADERS = {"Content-Type": "application/a2a+json", "A2A-Version": "1.0",
                "A2A-Extensions": f"{_DELEGATION},{_PROVENANCE}"}


def _rpc(client, method, params, headers=None, raw=None):
    body = raw if raw is not None else json.dumps(
        {"jsonrpc": "2.0", "id": "dogfood-rpc", "method": method, "params": params})
    return _request(client, "/rpc", headers=_RPC_HEADERS if headers is None else headers,
                    method="POST", body=body.encode())


def _message(job, message_id="message-1"):
    return {"message": {"messageId": message_id, "role": "ROLE_USER", "parts": [{"data": job}]},
            "configuration": {"returnImmediately": True, "historyLength": 0}}


def _remote_task_rows(db):
    with closing(sqlite3.connect(f"{db.as_uri()}?mode=ro", uri=True, timeout=5)) as conn:
        return conn.execute("SELECT envelope_id,idempotency_key,body_digest,current_state,state_version "
                            "FROM a2a_envelopes WHERE kind='tachi.remote_job/v1' ORDER BY 1").fetchall()


def _start_gateway(ctx, gateway, config):
    with gateway.log.open("w") as log:
        gateway.process = subprocess.Popen(
            [str(gateway.tachi), "a2a", "remote", "serve", "--config", str(config)],
            env=gateway.env, cwd=gateway.home, stdout=log, stderr=subprocess.STDOUT,
            start_new_session=True,
        )
    _wait_ready(ctx, gateway)


def _remote_tasks(ctx, gateway, ca, leaves, alpha, beta, db):
    now = datetime.now(timezone.utc).replace(microsecond=0)
    first = {"kind": "tachi.remote_job/v1", "sender": "agent-cloud", "recipient": "agent-mac",
             "trust_domain": "dogfood:remote", "idempotency_key": "job-first", "nonce": "nonce-first",
             "issued_at": now.isoformat().replace("+00:00", "Z"),
             "expires_at": (now + timedelta(minutes=10)).isoformat().replace("+00:00", "Z"),
             "repository": "owner/example", "head_sha": "a" * 40,
             "origin_claim": {"claim_id": "origin-claim", "transition_version": 4},
             "job": "review_revision", "question": "Review the selected revision."}

    def send(client, job, message_id="message-1"):
        status, result = _rpc(client, "SendMessage", _message(job, message_id))
        ctx.require("remote submission returns a Task", status == 200
                    and "task" in result.get("result", {}), result)
        return result["result"]["task"]

    status, card = _request(alpha, "/.well-known/agent-card.json")
    ctx.check("authenticated AgentCard advertises the closed JSON-RPC profile",
              status == 200 and card.get("supportedInterfaces", [{}])[0].get("protocolBinding") == "JSONRPC"
              and card.get("supportedInterfaces", [{}])[0].get("protocolVersion") == "1.0"
              and card.get("securitySchemes", {}).get("owner_mtls") == {"mtlsSecurityScheme": {}}
              and {entry["uri"] for entry in card.get("capabilities", {}).get("extensions", [])
                   if entry.get("required")} == {_DELEGATION, _PROVENANCE}, card)
    before = _remote_task_rows(db)
    for headers, expected in (({**_RPC_HEADERS, "A2A-Extensions": _DELEGATION}, -32008),
                              ({**_RPC_HEADERS, "A2A-Version": "0.3"}, -32009)):
        status, result = _rpc(alpha, "SendMessage", _message(first), headers=headers)
        ctx.check("unsupported protocol negotiation is rejected before persistence",
                  status == 200 and result.get("error", {}).get("code") == expected
                  and _remote_task_rows(db) == before, result)
    task = send(alpha, first)
    provenance = task.get("metadata", {}).get(_PROVENANCE, {})
    ctx.check("destination refusal distinguishes received from authorization and start",
              task.get("status", {}).get("state") == "TASK_STATE_REJECTED"
              and provenance.get("local_claim") is None and provenance.get("local_run_id") is None
              and provenance.get("origin_claim") == first["origin_claim"]
              and provenance.get("revision") == 2
              and [receipt.get("fact") for receipt in provenance.get("receipts", [])]
                  == ["received", "authorization_refused"]
              and provenance["receipts"][-1].get("detail") == {"reason": "execution_unavailable"}, task)
    canonical = json.dumps(first, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode()
    ctx.check("receipt binds the complete immutable business digest",
              provenance.get("input_digest") == hashlib.sha256(canonical).hexdigest(), provenance)
    replay = send(alpha, first, "different-message-id")
    ctx.check("message IDs do not change durable business replay", replay == task, replay)

    race = {**first, "idempotency_key": "job-race", "nonce": "nonce-race"}
    def racing_sender():
        with closing(_client(ca, gateway.port, leaves["cloud"])) as client:
            return _rpc(client, "SendMessage", _message(race))
    with ThreadPoolExecutor(max_workers=2) as pool:
        results = list(pool.map(lambda _: racing_sender(), range(2)))
    race_ids = [result.get("result", {}).get("task", {}).get("id") for _, result in results]
    ctx.check("concurrent first submissions allocate one durable task",
              all(status == 200 for status, _ in results) and race_ids[0] is not None
              and race_ids[0] == race_ids[1]
              and sum(row[1] == "job-race" for row in _remote_task_rows(db)) == 1, results)

    before = _remote_task_rows(db)
    conflicts = [("cross-repository key reuse", {**first, "repository": "owner/other"}),
                 ("changed head with same key", {**first, "head_sha": "b" * 40}),
                 ("nonce reuse under a new key", {**first, "idempotency_key": "job-other-key"})]
    for label, changed in conflicts:
        status, result = _rpc(alpha, "SendMessage", _message(changed))
        ctx.check(label + " is refused without rewriting history",
                  status == 200 and result.get("error", {}).get("code") == -32602
                  and _remote_task_rows(db) == before, result)

    lost = {**first, "idempotency_key": "job-lost-ack", "nonce": "nonce-lost-ack"}
    with closing(_client(ca, gateway.port, leaves["cloud"])) as client:
        raw = json.dumps({"jsonrpc": "2.0", "id": "lost-ack", "method": "SendMessage",
                          "params": _message(lost)})
        client.request("POST", "/rpc", body=raw.encode(), headers=_RPC_HEADERS)
        deadline = time.monotonic() + 5
        observed = []
        while time.monotonic() < deadline:
            observed = [row for row in _remote_task_rows(db) if row[1] == "job-lost-ack"]
            if observed:
                break
            time.sleep(0.01)
        ctx.require("destination commits before the intentionally unread acknowledgment",
                    len(observed) == 1, observed)
        # Closing without getresponse models the response being lost to the origin.
    with closing(_client(ca, gateway.port, leaves["cloud"])) as client:
        recovered = send(client, lost)
    ctx.check("fresh TLS connection reconciles a lost acknowledgment without a new task",
              recovered.get("id") == observed[0][0]
              and sum(row[1] == "job-lost-ack" for row in _remote_task_rows(db)) == 1, recovered)

    for method in ("GetTask", "CancelTask", "SubscribeToTask"):
        status, foreign = _rpc(beta, method, {"id": task["id"]})
        _, missing = _rpc(beta, method, {"id": "remote-task-missing"})
        ctx.check(f"another enrolled principal cannot {method} a task by ID",
                  status == 200 and foreign == missing
                  and foreign.get("error", {}).get("code") == -32001, foreign)
    _, empty = _rpc(beta, "ListTasks", {"pageSize": 1, "historyLength": 0})
    ctx.check("listing filters unauthorized tasks before totals or cursors",
              empty.get("result") == {"tasks": [], "totalSize": 0, "pageSize": 1, "nextPageToken": ""}, empty)
    _, foreign_cursor = _rpc(beta, "ListTasks", {"pageSize": 1, "pageToken": task["id"]})
    ctx.check("a foreign pagination cursor grants no task access",
              foreign_cursor.get("error", {}).get("code") == -32602, foreign_cursor)
    for method, expected in (("CancelTask", -32002), ("SubscribeToTask", -32004)):
        _, result = _rpc(alpha, method, {"id": task["id"]})
        ctx.check(f"terminal refusal does not fabricate {method} success",
                  result.get("error", {}).get("code") == expected, result)

    before = _remote_task_rows(db)
    expired = {**first, "idempotency_key": "expired-first", "nonce": "expired-nonce",
               "issued_at": "2000-01-01T00:00:00Z", "expires_at": "2000-01-01T00:10:00Z"}
    dgx = {key: value for key, value in first.items() if key != "question"}
    dgx.update(sender="agent-second", job="verify_pr", pull_request=42,
               idempotency_key="job-dgx", nonce="nonce-dgx")
    invalid = [("expired first submission", alpha, expired),
               ("worker-selected command", alpha, {**first, "command": "whoami"}),
               ("DGX2 memory context", beta, {**dgx, "context": {"source_ref": "note:private",
                    "source_revision": "v1", "text": "Selected note",
                    "sha256": hashlib.sha256(b"Selected note").hexdigest()}}),
               ("DGX2 review question", beta, {**dgx, "question": ""}),
               ("spoofed sender in business data", beta, first),
               ("wrong audience domain", alpha, {**first, "trust_domain": "another-owner"})]
    for label, client, invalid_job in invalid:
        _, result = _rpc(client, "SendMessage", _message(invalid_job))
        ctx.check(label + " is refused before durable submission",
                  "error" in result and _remote_task_rows(db) == before, result)
    duplicate = json.dumps({"jsonrpc": "2.0", "id": "duplicate", "method": "SendMessage",
                            "params": _message(first)})
    duplicate = duplicate.replace('"sender": "agent-cloud"',
                                  '"sender": "agent-second", "sender": "agent-cloud"')
    _, result = _rpc(alpha, "SendMessage", {}, raw=duplicate)
    ctx.check("duplicate authority fields are rejected before JSON object collapse",
              "error" in result and _remote_task_rows(db) == before, result)

    ids, cursor, pages = [], None, []
    for _ in range(4):
        params = {"pageSize": 1, "historyLength": 0, "includeArtifacts": False}
        if cursor:
            params["pageToken"] = cursor
        _, result = _rpc(alpha, "ListTasks", params)
        page = result.get("result", {})
        pages.append(page)
        ids.extend(entry["id"] for entry in page.get("tasks", []))
        cursor = page.get("nextPageToken")
        if not cursor:
            break
    ctx.check("bounded pagination returns each authorized task exactly once",
              len(ids) == len(set(ids)) == 3 and not cursor
              and all(page.get("totalSize") == 3 for page in pages), pages)
    beta_task = send(beta, dgx)
    with closing(sqlite3.connect(f"{db.as_uri()}?mode=ro", uri=True)) as conn:
        counts = {table: conn.execute(f"SELECT COUNT(*) FROM {table}").fetchone()[0]
                  for table in ("session_claims", "harness_session_attachments", "dispatch_outcomes")}
    ctx.check("rejected remote jobs create no local claims or execution artifacts",
              all(count == 0 for count in counts.values()), counts)
    return dgx, beta_task


def _origin_submissions(ctx, origin, origin_config, origin_path, gateway, ca, leaves,
                        root, McpSession, make_fixture_repo, free_port):
    """Exercise real origin CLI + MCP claim + gateway; inject lost TLS replies."""
    repo = make_fixture_repo(root)
    subprocess.run(["git", "-C", str(repo), "remote", "set-url", "origin",
                    "https://github.com/owner/example.git"], check=True, env=origin.env)
    head = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"],
                                   env=origin.env, text=True).strip()
    origin.start()
    source = McpSession(origin.url, {"X-Tachi-Workspace-Root": str(repo),
                                   "X-Tachi-Agent-Identity": "agent-cloud"})
    lease = (datetime.now(timezone.utc) + timedelta(minutes=10)).isoformat().replace("+00:00", "Z")
    ok, claim, raw = source.call("tachi_task", action="claim", claim_scope=["src/egress.rs"],
        claim_mode="read_only", claim_role="reviewer", worktree_path=str(repo),
        expected_head=head, lease_expires_at=lease, issue_ref="owner/example#1940")
    ctx.require("origin obtains its WorkClaim through actual MCP", ok, claim if ok else raw)
    db = origin.app_home / "global" / "tachi-memory.db"
    with closing(sqlite3.connect(db)) as conn:
        project = conn.execute("SELECT canonical_project FROM session_claims WHERE claim_id=?",
                               (claim["claim_id"],)).fetchone()[0]

    # The test proxy forwards requests to the real gateway and injects faults
    # into replies. It owns the test certificate only for this loopback drill.
    control = {"mode": "pass", "bodies": [], "http": 0}
    committed, release = threading.Event(), threading.Event()

    class Proxy(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *_args):
            pass

        def forward(self, method, body=None):
            control["http"] += 1
            client = _client(ca, gateway.port, leaves["cloud"])
            try:
                return _request(client, self.path, dict(self.headers), method, body)
            finally:
                client.close()

        def reply(self, status, payload):
            encoded = json.dumps(payload).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/a2a+json")
            self.send_header("A2A-Version", "1.0")
            self.send_header("A2A-Extensions", f"{_DELEGATION},{_PROVENANCE}")
            self.send_header("Content-Length", str(len(encoded)))
            self.end_headers()
            self.wfile.write(encoded)

        def do_GET(self):
            response = self.forward("GET")
            hook = control.pop("after_health", None)
            if hook is not None:
                hook()
            self.reply(*response)

        def do_POST(self):
            body = self.rfile.read(int(self.headers["Content-Length"]))
            control["bodies"].append(body)
            status, payload = self.forward("POST", body)
            mode = control["mode"]
            if mode == "hold_once":
                control["mode"] = "pass"
                committed.set()
                release.wait(timeout=20)
            if mode in ("drop_once", "drop_all", "hold_once"):
                if mode == "drop_once":
                    control["mode"] = "pass"
                self.close_connection = True
                try:
                    self.connection.shutdown(socket.SHUT_RDWR)
                except OSError as error:
                    if error.errno != errno.ENOTCONN:
                        raise
                finally:
                    self.connection.close()
                return
            if mode == "wrong_receipt":
                payload["result"]["task"]["metadata"][_PROVENANCE]["input_digest"] = "f" * 64
            method = json.loads(body)["method"]
            if mode == "empty_list" and method == "ListTasks":
                payload["result"].update(tasks=[], totalSize=0, nextPageToken="")
            if mode == "missing_get" and method == "GetTask":
                del payload["result"]
                payload["error"] = {"code": -32001, "message": "Task not found"}
            if mode == "changed_history" and method == "GetTask":
                # Still a valid refusal in isolation. It disagrees with ListTasks.
                receipts = payload["result"]["metadata"][_PROVENANCE]["receipts"]
                receipts[-1]["detail"]["reason"] = "policy_denied"
            self.reply(status, payload)

    proxy = ThreadingHTTPServer(("127.0.0.1", free_port()), Proxy)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.minimum_version = context.maximum_version = ssl.TLSVersion.TLSv1_3
    context.load_cert_chain(leaves["server"]["certificate"], leaves["server"]["private_key"])
    context.load_verify_locations(cafile=str(ca))
    context.verify_mode = ssl.CERT_REQUIRED
    proxy.socket = context.wrap_socket(proxy.socket, server_side=True)
    thread = threading.Thread(target=proxy.serve_forever, daemon=True)
    thread.start()
    original = json.loads(json.dumps(origin_config))
    configured = json.loads(json.dumps(origin_config))
    configured["origin_database"] = str(db)
    configured["peers"][0]["endpoint"] = f"https://localhost:{proxy.server_port}"
    configured["peers"][0]["outbound"] = [{"repository": "owner/example", "canonical_project": project,
                                          "jobs": ["review_revision", "verify_pr"]}]
    _private_text(origin_path, json.dumps(configured))

    def cli(action, *args, success=True):
        result = _run(ctx, origin, f"origin {action} completes", [str(origin.tachi), "a2a", "remote",
                      action, "--config", str(origin_path), *args])
        if success:
            ctx.require(f"origin {action} succeeds", result.returncode == 0, _output(result))
            return json.loads(result.stdout)
        return result

    def request(case, **changes):
        now = datetime.now(timezone.utc).replace(microsecond=0)
        job = {"kind": "tachi.remote_job/v1", "sender": "agent-cloud", "recipient": "agent-mac",
               "trust_domain": configured["trust_domain"], "idempotency_key": f"origin-{case}",
               "nonce": f"nonce-origin-{case}", "issued_at": now.isoformat().replace("+00:00", "Z"),
               "expires_at": (now + timedelta(minutes=10)).isoformat().replace("+00:00", "Z"),
               "repository": "owner/example", "head_sha": head,
               "origin_claim": {"claim_id": claim["claim_id"], "transition_version": claim["transition_version"]},
               "job": "review_revision", "question": "Private selected origin review question", **changes}
        path = root / f"origin-{case}.json"
        _private_text(path, json.dumps(job))
        return path

    def prepare(case, **changes):
        path = request(case, **changes)
        return cli("submit", "--request", str(path), "--prepare-only"), path

    def task_count(key):
        with closing(sqlite3.connect(gateway.app_home / "global.db")) as conn:
            return conn.execute("SELECT COUNT(*) FROM a2a_envelopes WHERE issuer_agent_identity_id='agent-cloud' AND idempotency_key=?",
                                (key,)).fetchone()[0]

    process = None
    authority_gateway = None
    try:
        pending, path = prepare("positive")
        ctx.check("origin freezes the input before all network I/O", pending["current_state"] == "pending"
                  and pending["attempts"] == 0 and control["http"] == 0 and "body" not in pending, pending)
        refused = cli("resume", "--submission", pending["submission_id"])
        ctx.check("real TLS refusal binds one origin submission to one destination task",
                  refused["current_state"] == "refused" and refused["attempts"] == 1
                  and refused["remote_receipt"]["metadata"][_PROVENANCE]["input_digest"] == pending["body_digest"]
                  and task_count(pending["idempotency_key"]) == 1, refused)
        before = control["http"]
        replay = cli("submit", "--request", str(path))
        ctx.check("terminal origin replay performs no network I/O", replay == refused and control["http"] == before,
                  {"same_snapshot": replay == refused, "http_unchanged": control["http"] == before})
        changed = json.loads(path.read_text())
        changed["question"] = "Different selected input"
        _private_text(path, json.dumps(changed))
        result = cli("submit", "--request", str(path), success=False)
        ctx.check("origin rejects same-key changed payload before I/O", result.returncode != 0
                  and control["http"] == before, _output(result))

        control["mode"] = "drop_once"
        pending, _ = prepare("lost-ack")
        start = len(control["bodies"])
        recovered = cli("resume", "--submission", pending["submission_id"])
        ctx.check("lost acknowledgment retries identical bytes and recovers the original task",
                  recovered["current_state"] == "refused" and recovered["attempts"] == 2
                  and len(control["bodies"][start:]) == 2 and len(set(control["bodies"][start:])) == 1
                  and task_count(pending["idempotency_key"]) == 1,
                  {"state": recovered["current_state"], "attempts": recovered["attempts"],
                   "destination_tasks": task_count(pending["idempotency_key"])})

        control["mode"] = "drop_all"
        pending, _ = prepare("exhausted")
        start = len(control["bodies"])
        exhausted = cli("resume", "--submission", pending["submission_id"])
        before = control["http"]
        again = cli("resume", "--submission", pending["submission_id"])
        ctx.check("three lost replies exhaust one frozen submission without fabricating refusal",
                  exhausted["current_state"] == "unknown" and exhausted["attempts"] == 3
                  and not exhausted["retry_allowed"] and exhausted["remote_receipt"] is None
                  and again == exhausted and control["http"] == before
                  and len(control["bodies"][start:]) == 3 and len(set(control["bodies"][start:])) == 1
                  and task_count(pending["idempotency_key"]) == 1, exhausted)

        control["mode"] = "pass"
        destination_db = gateway.app_home / "global.db"
        prior = _remote_task_rows(destination_db)
        [task_id] = [row[0] for row in prior if row[1] == pending["idempotency_key"]]
        submission_id = pending["submission_id"]
        canceled = cli("cancel", "--submission", submission_id, success=False)
        ctx.check("cancel cannot discover a missing task ID or send a cancellation",
                  canceled.returncode != 0 and control["http"] == before, _output(canceled))
        for mode in ("empty_list", "missing_get", "changed_history"):
            control["mode"] = mode
            offset = len(control["bodies"])
            unresolved = cli("status", "--submission", submission_id, "--reconcile", success=False)
            methods = [json.loads(body)["method"] for body in control["bodies"][offset:]]
            expected = ["ListTasks"] if mode == "empty_list" else ["ListTasks", "GetTask"]
            snapshot = cli("status", "--submission", submission_id)
            ctx.check(f"{mode} leaves the exhausted origin unchanged",
                      unresolved.returncode != 0 and methods == expected and snapshot == exhausted, methods)

        control["mode"] = "pass"
        offset = len(control["bodies"])
        reconciled = cli("status", "--submission", submission_id, "--reconcile")
        calls = [json.loads(body) for body in control["bodies"][offset:]]
        methods = [call["method"] for call in calls]
        ctx.check("explicit reconciliation finds the original task after all replies were lost",
                  methods == ["ListTasks", "GetTask"]
                  and sum(json.loads(b)["method"] == "SendMessage" for b in control["bodies"][start:]) == 3
                  and calls[0]["params"].get("includeArtifacts") is False
                  and calls[-1]["params"]["id"] == task_id
                  and reconciled["remote_task_id"] == task_id and reconciled["attempts"] == 3
                  and reconciled["current_state"] == "refused" and not reconciled["retry_allowed"]
                  and reconciled["remote_receipt"]["metadata"][_PROVENANCE]["input_digest"] == pending["body_digest"]
                  and _remote_task_rows(destination_db) == prior, methods)
        before = control["http"]
        offline = cli("status", "--submission", submission_id)
        ctx.check("offline status reads the recovered receipt without network I/O",
                  offline == reconciled and control["http"] == before, offline)

        control["mode"] = "wrong_receipt"
        pending, _ = prepare("wrong-receipt")
        wrong = cli("resume", "--submission", pending["submission_id"])
        ctx.check("an authenticated but mismatched receipt remains unresolved",
                  wrong["current_state"] == "unknown" and wrong["attempts"] == 1
                  and wrong["last_error"] == "invalid_response" and wrong["remote_receipt"] is None
                  and not wrong["retry_allowed"], wrong)

        control["mode"] = "hold_once"
        pending, _ = prepare("crash")
        start = len(control["bodies"])
        process = subprocess.Popen([str(origin.tachi), "a2a", "remote", "resume", "--config", str(origin_path),
                                    "--submission", pending["submission_id"]], env=origin.env, cwd=origin.home,
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        ctx.require("destination commits before simulated origin crash", committed.wait(timeout=15), "real gateway reply held")
        process.kill()
        process.communicate(timeout=5)
        release.set()
        crashed = cli("status", "--submission", pending["submission_id"])
        early = cli("resume", "--submission", pending["submission_id"])
        ctx.check("restart retains the in-flight attempt and fences early recovery",
                  crashed == early and early["current_state"] == "in_flight" and early["attempts"] == 1
                  and len(control["bodies"][start:]) == 1, early)
        until = datetime.fromisoformat(early["attempt_until"].replace("Z", "+00:00"))
        time.sleep(max(0, (until - datetime.now(timezone.utc)).total_seconds()) + 0.05)
        resumed = cli("resume", "--submission", pending["submission_id"])
        ctx.check("crashed origin recovers through the same durable key after reservation expiry",
                  resumed["current_state"] == "refused" and resumed["attempts"] == 2
                  and len(control["bodies"][start:]) == 2 and len(set(control["bodies"][start:])) == 1
                  and task_count(pending["idempotency_key"]) == 1, resumed)

        pending, _ = prepare("endpoint-change")
        changed_config = json.loads(json.dumps(configured))
        changed_config["peers"][0]["endpoint"] = f"https://localhost:{free_port()}"
        _private_text(origin_path, json.dumps(changed_config))
        before = control["http"]
        stopped = cli("resume", "--submission", pending["submission_id"])
        ctx.check("existing submission cannot be redirected to another endpoint",
                  stopped["current_state"] == "blocked" and stopped["attempts"] == 0
                  and control["http"] == before, stopped)
        _private_text(origin_path, json.dumps(configured))

        changed_config = json.loads(json.dumps(configured))
        changed_config["peers"][0]["public_key_sha256"] = leaves["second"]["public_key_sha256"]
        _private_text(origin_path, json.dumps(changed_config))
        pending, _ = prepare("wrong-pin")
        before = control["http"]
        pin = cli("resume", "--submission", pending["submission_id"])
        ctx.check("outbound task bytes never reach a destination with the wrong enrolled key",
                  pin["current_state"] == "unknown" and pin["attempts"] == 3 and control["http"] == before, pin)
        _private_text(origin_path, json.dumps(configured))

        before = control["http"]
        for case, change in (("forged-claim", {"origin_claim": {"claim_id": "unowned", "transition_version": 0}}),
                             ("wrong-head", {"head_sha": "f" * 40}),
                             ("dgx-context", {"job": "verify_pr", "pull_request": 1940})):
            result = cli("submit", "--request", str(request(case, **change)), success=False)
            ctx.check(f"origin refuses {case} before any HTTP", result.returncode != 0
                      and control["http"] == before, _output(result))

        pending, _ = prepare("released-claim")
        ok, released, raw = source.call("tachi_task", action="release", claim_id=claim["claim_id"],
                                       transition_version=claim["transition_version"])
        ctx.require("origin WorkClaim releases through MCP", ok, released if ok else raw)
        before = control["http"]
        stale = cli("resume", "--submission", pending["submission_id"])
        ctx.check("current claim release blocks already prepared egress",
                  stale["current_state"] == "blocked" and stale["attempts"] == 0
                  and stale["last_error"] == "origin_authority_changed" and control["http"] == before, stale)

        # Claims/submissions and key retirement may use separate existing stores.
        ok, claim, raw = source.call("tachi_task", action="claim", claim_scope=["src/egress.rs"],
            claim_mode="read_only", claim_role="reviewer", worktree_path=str(repo), expected_head=head,
            lease_expires_at=lease, issue_ref="owner/example#1940")
        ctx.require("fresh origin claim for revocation boundary", ok, claim if ok else raw)
        authority_gateway = type(origin)(origin.tachi, root / "origin-authority-process", free_port())
        authority_config = {**configured, "bind": f"127.0.0.1:{authority_gateway.port}"}
        authority_path = root / "origin-authority.json"
        _private_text(authority_path, json.dumps(authority_config))
        _start_gateway(ctx, authority_gateway, authority_path)
        destination = _client(ca, authority_gateway.port, leaves["server"])
        try:
            status, admitted = _request(destination)
        finally:
            destination.close()
        ctx.require("destination key has a real admission in origin gateway authority", status == 200,
                    {"status": status, "peer": admitted.get("peer")})
        after_tls, _ = prepare("revoke-after-health")
        before_tls, _ = prepare("revoke-before-attempt")

        def revoke_after_health():
            control["revocation"] = subprocess.run([str(origin.tachi), "a2a", "remote", "revoke",
                "--config", str(origin_path), "--admission", admitted["peer"]["admission_id"]],
                env=origin.env, cwd=origin.home, capture_output=True, timeout=15)

        control["after_health"] = revoke_after_health
        start = len(control["bodies"])
        denied = cli("resume", "--submission", after_tls["submission_id"])
        ctx.require("operator revocation during health commits in gateway ledger",
                    control["revocation"].returncode == 0, _output(control["revocation"]))
        with closing(sqlite3.connect(db)) as conn:
            origin_revocations = conn.execute("SELECT COUNT(*) FROM identity_admission_verification_revocations").fetchone()[0]
        with closing(sqlite3.connect(origin.app_home / "global.db")) as conn:
            gateway_revocations = conn.execute("SELECT COUNT(*) FROM identity_admission_verification_revocations").fetchone()[0]
        ctx.check("gateway revocation after TLS prevents POST even when claim DB has no revocation",
                  denied["current_state"] == "unknown" and denied["attempts"] == 1
                  and denied["last_error"] == "destination_authority_changed" and not denied["retry_allowed"]
                  and len(control["bodies"]) == start and origin_revocations == 0 and gateway_revocations == 1, denied)
        before = control["http"]
        denied = cli("resume", "--submission", before_tls["submission_id"], success=False)
        fresh = cli("submit", "--request", str(request("revoked-key")), success=False)
        untouched = cli("status", "--submission", before_tls["submission_id"])
        ctx.check("gateway key retirement blocks new and already prepared submissions before any HTTP",
                  denied.returncode != 0 and fresh.returncode != 0 and untouched["attempts"] == 0
                  and control["http"] == before, {"resume": _output(denied), "submit": _output(fresh)})
    finally:
        release.set()
        if process is not None and process.poll() is None:
            process.kill()
            process.communicate(timeout=5)
        proxy.shutdown()
        proxy.server_close()
        thread.join(timeout=5)
        origin.stop()
        if authority_gateway is not None:
            authority_gateway.stop()
        _private_text(origin_path, json.dumps(original))


def _admit_only_lifecycle(ctx, root, Daemon, McpSession, make_fixture_repo, free_port, ca, leaves):
    """Verify real-TLS AdmitOnly admission, slot cap, cancel, cross-peer isolation, and GetTask reconcile."""
    admit_root = root / "admit-only"
    admit_root.mkdir(mode=0o700)
    gw = Daemon(ctx.daemon.tachi, admit_root / "gateway", free_port())
    orig = Daemon(ctx.daemon.tachi, admit_root / "origin", free_port())
    gw.app_home.chmod(0o700)
    orig.app_home.chmod(0o700)
    repo = make_fixture_repo(admit_root).resolve()
    subprocess.run(["git", "-C", str(repo), "remote", "set-url", "origin",
                    "https://github.com/owner/admit.git"], check=True, env=orig.env)
    head = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"],
                                   env=orig.env, text=True).strip()
    subprocess.run(["git", "-C", str(repo), "update-ref", "refs/pull/99/head", head],
                   check=True, env=orig.env)
    canonical_project = hashlib.sha256(b"admit-project").hexdigest()
    domain = "dogfood:remote-admit"

    gw_config = {
        "schema_version": "tachi.remote_gateway.v1",
        "agent_identity_id": "agent-mac",
        "host_id": "host-mac",
        "issuer_id": "issuer-admit-gw",
        "trust_domain": domain,
        "home": str(gw.app_home),
        "bind": f"127.0.0.1:{gw.port}",
        "public_endpoint": f"https://localhost:{gw.port}",
        "certificate": leaves["server"]["certificate"],
        "private_key": leaves["server"]["private_key"],
        "peer_ca": str(ca),
        "execution_mode": "admit_only",
        "destinations": [{
            "repository": "owner/admit",
            "canonical_project": canonical_project,
            "repo_root": str(repo),
            "allowed_jobs": ["review_revision", "verify_pr"],
            "review_profile": "codex_sol_review",
            "verify_policy": "dgx2_acceptance_v1",
            "resource_slot": "slot-mac-1",
            "max_concurrent_runs": 1,
            "lease_ttl_secs": 600,
        }],
        "peers": [
            {
                "agent_identity_id": "agent-cloud",
                "host_id": "host-cloud",
                "public_key_sha256": leaves["cloud"]["public_key_sha256"],
                "repositories": [{"repository": "owner/admit", "jobs": ["review_revision", "verify_pr"]}],
            },
            {
                "agent_identity_id": "agent-second",
                "host_id": "host-second",
                "public_key_sha256": leaves["second"]["public_key_sha256"],
                "repositories": [{"repository": "owner/admit", "jobs": ["review_revision", "verify_pr"]}],
            },
        ],
    }
    orig_config = {
        "schema_version": "tachi.remote_gateway.v1",
        "agent_identity_id": "agent-cloud",
        "host_id": "host-cloud",
        "issuer_id": "issuer-admit-orig",
        "trust_domain": domain,
        "home": str(orig.app_home),
        "origin_database": str(orig.app_home / "global" / "tachi-memory.db"),
        "bind": f"127.0.0.1:{orig.port}",
        "certificate": leaves["cloud"]["certificate"],
        "private_key": leaves["cloud"]["private_key"],
        "peer_ca": str(ca),
        "peers": [{
            "agent_identity_id": "agent-mac",
            "host_id": "host-mac",
            "public_key_sha256": leaves["server"]["public_key_sha256"],
            "endpoint": f"https://localhost:{gw.port}",
            "outbound": [{
                "repository": "owner/admit",
                "canonical_project": "",
                "jobs": ["review_revision", "verify_pr"],
            }],
        }],
    }
    gw_path = admit_root / "gateway.json"
    orig_path = admit_root / "origin.json"
    _private_text(gw_path, json.dumps(gw_config))
    orig.start()
    alpha = beta = None
    try:
        source = McpSession(orig.url, {"X-Tachi-Workspace-Root": str(repo),
                                       "X-Tachi-Agent-Identity": "agent-cloud"})
        lease = (datetime.now(timezone.utc) + timedelta(minutes=10)).isoformat().replace("+00:00", "Z")
        ok, claim, raw = source.call("tachi_task", action="claim", claim_scope=["src/main.rs"],
            claim_mode="read_only", claim_role="reviewer", worktree_path=str(repo),
            expected_head=head, lease_expires_at=lease, issue_ref="owner/admit#rev")
        ctx.require("admit-only origin obtains WorkClaim", ok, claim if ok else raw)
        with closing(sqlite3.connect(orig.app_home / "global" / "tachi-memory.db")) as conn:
            orig_project = conn.execute("SELECT canonical_project FROM session_claims WHERE claim_id=?",
                                        (claim["claim_id"],)).fetchone()[0]
        orig_config["peers"][0]["outbound"][0]["canonical_project"] = orig_project
        _private_text(orig_path, json.dumps(orig_config))

        _start_gateway(ctx, gw, gw_path)
        gw_db = gw.app_home / "global.db"
        alpha = _client(ca, gw.port, leaves["cloud"])
        beta = _client(ca, gw.port, leaves["second"])

        now = datetime.now(timezone.utc).replace(microsecond=0)
        req_file = admit_root / "job-admit.json"
        req_payload = {
            "kind": "tachi.remote_job/v1",
            "sender": "agent-cloud",
            "recipient": "agent-mac",
            "trust_domain": domain,
            "idempotency_key": "admit-job-1",
            "nonce": "admit-nonce-1",
            "issued_at": now.isoformat().replace("+00:00", "Z"),
            "expires_at": (now + timedelta(minutes=10)).isoformat().replace("+00:00", "Z"),
            "repository": "owner/admit",
            "head_sha": head,
            "origin_claim": {"claim_id": claim["claim_id"], "transition_version": claim["transition_version"]},
            "job": "review_revision",
            "question": "Review committed head in admit_only mode.",
        }
        _private_text(req_file, json.dumps(req_payload))

        orig_cli = partial(_origin_cli, ctx, orig, orig_path, "admit-only")

        submitted = orig_cli("initial admission", "submit", "--request", str(req_file))
        prov = submitted["remote_receipt"]["metadata"][_PROVENANCE]
        ctx.check("admit_only admits valid commit into TASK_STATE_SUBMITTED with zero workers spawned",
                  submitted["current_state"] == "submitted"
                  and submitted["remote_receipt"]["status"]["state"] == "TASK_STATE_SUBMITTED"
                  and prov["local_claim"] is not None and prov["local_run_id"] is not None
                  and [r["fact"] for r in prov["receipts"]] == ["received", "admitted"], submitted)
        def admission_counts():
            with closing(sqlite3.connect(gw_db)) as conn:
                return (
                    conn.execute("SELECT COUNT(*) FROM a2a_remote_runs").fetchone()[0],
                    conn.execute("SELECT COUNT(*) FROM session_claims WHERE state='active'").fetchone()[0],
                    conn.execute("SELECT COUNT(*) FROM dispatch_outcomes").fetchone()[0],
                )

        run_count, claim_count, exec_count = admission_counts()
        ctx.check("admit_only creates 1 run, 1 active local claim, and 0 worker dispatches",
                  run_count == 1 and claim_count == 1 and exec_count == 0,
                  {"runs": run_count, "claims": claim_count, "dispatches": exec_count})

        replayed = orig_cli("admission replay", "submit", "--request", str(req_file))
        with closing(sqlite3.connect(gw_db)) as conn:
            after_replay_runs = conn.execute("SELECT COUNT(*) FROM a2a_remote_runs").fetchone()[0]
        ctx.check("admit_only replay returns original task without creating a second run",
                  replayed["remote_task_id"] == submitted["remote_task_id"] and after_replay_runs == 1,
                  replayed)

        wrong_head = {**req_payload, "idempotency_key": "admit-wrong-head", "nonce": "admit-nonce-wh",
                      "head_sha": "f" * 40}
        _, wh_res = _rpc(alpha, "SendMessage", _message(wrong_head))
        wh_task = wh_res.get("result", {}).get("task", {})
        ctx.check("admit_only rejects missing head_sha cleanly",
                  wh_task.get("status", {}).get("state") == "TASK_STATE_REJECTED"
                  and wh_task.get("metadata", {}).get(_PROVENANCE, {}).get("receipts", [{}])[-1].get("detail")
                      == {"reason": "head_not_found"}, wh_res)

        subprocess.run(["git", "-C", str(repo), "update-ref", "refs/tags/refs/pull/98/head", head],
                       check=True, env=orig.env)
        unseeded_pr = {**req_payload, "job": "verify_pr", "pull_request": 98,
                       "idempotency_key": "admit-pr-unseeded", "nonce": "admit-nonce-pr98"}
        unseeded_pr.pop("question")
        _, pr98_res = _rpc(alpha, "SendMessage", _message(unseeded_pr))
        pr98_task = pr98_res.get("result", {}).get("task", {})
        ctx.check("admit_only rejects verify_pr when trusted PR head ref is missing or mismatched",
                  pr98_task.get("status", {}).get("state") == "TASK_STATE_REJECTED"
                  and pr98_task.get("metadata", {}).get(_PROVENANCE, {}).get("receipts", [{}])[-1].get("detail")
                      == {"reason": "head_not_found"}, pr98_res)

        slot_full = {**req_payload, "job": "verify_pr", "pull_request": 99,
                     "idempotency_key": "admit-slot-full", "nonce": "admit-nonce-sf"}
        slot_full.pop("question")
        _, sf_res = _rpc(alpha, "SendMessage", _message(slot_full))
        sf_task = sf_res.get("result", {}).get("task", {})
        ctx.check("admit_only rejects concurrent excess with resource_exhausted",
                  sf_task.get("status", {}).get("state") == "TASK_STATE_REJECTED"
                  and sf_task.get("metadata", {}).get(_PROVENANCE, {}).get("receipts", [{}])[-1].get("detail")
                      == {"reason": "resource_exhausted"}, sf_res)

        expected = [submitted["remote_receipt"], wh_task, pr98_task, sf_task]
        _, listed = _rpc(alpha, "ListTasks", {"pageSize": len(expected)})
        page = listed.get("result", {})
        ctx.check("mixed ListTasks page preserves each task's run identity and ordered receipts",
                  page.get("totalSize") == len(expected) and page.get("nextPageToken") == ""
                  and sorted(page.get("tasks", []), key=lambda task: task["id"])
                  == sorted(expected, key=lambda task: task["id"]), listed)

        task_id = submitted["remote_task_id"]
        for method in ("GetTask", "CancelTask"):
            _, foreign = _rpc(beta, method, {"id": task_id})
            ctx.check(f"admit_only cross-peer {method} returns TaskNotFound",
                      foreign.get("error", {}).get("code") == -32001, foreign)

        _, canceled = _rpc(alpha, "CancelTask", {"id": task_id})
        cancel_res = canceled.get("result", {})
        ctx.check("admit_only CancelTask adds cancel_requested receipt while keeping TASK_STATE_SUBMITTED",
                  cancel_res.get("status", {}).get("state") == "TASK_STATE_SUBMITTED"
                  and [r.get("fact") for r in cancel_res.get("metadata", {}).get(_PROVENANCE, {}).get("receipts", [])]
                      == ["received", "admitted", "cancel_requested"], canceled)

        gw.stop()
        offline = _run(ctx, orig, "reconcile during gateway outage", [
            str(orig.tachi), "a2a", "remote", "status", "--config", str(orig_path),
            "--submission", submitted["submission_id"], "--reconcile",
        ])
        ctx.check("offline reconcile fails at the gateway health request",
                  offline.returncode != 0 and "error sending request" in _output(offline)
                  and f":{gw.port}/health" in _output(offline), _output(offline))
        stale = orig_cli("gateway outage", "status", "--submission", submitted["submission_id"])
        ctx.check("offline status retains admission revision 2 while the gateway has revision 3",
                  stale["remote_receipt"] == submitted["remote_receipt"] and prov["revision"] == 2
                  and cancel_res["metadata"][_PROVENANCE]["revision"] == 3
                  and stale["remote_task_id"] == task_id and stale["attempts"] == 1, stale)

        _start_gateway(ctx, gw, gw_path)
        reconciled = orig_cli("canceled admission", "status", "--submission", submitted["submission_id"], "--reconcile")
        ctx.check("origin status --reconcile updates local snapshot via GetTask without resending",
                  reconciled["current_state"] == "submitted" and reconciled["attempts"] == 1
                  and reconciled["remote_receipt"]["metadata"][_PROVENANCE]["revision"] == 3, reconciled)
        restored = reconciled["remote_receipt"]["metadata"][_PROVENANCE]
        counts = admission_counts()
        ctx.check("gateway restart preserves the cancellation request and original admission",
                  reconciled["remote_receipt"] == cancel_res and reconciled["remote_task_id"] == task_id
                  and all(restored[key] == prov[key] for key in ("input_digest", "local_run_id", "local_claim"))
                  and counts == (1, 1, 0), {"receipt": reconciled["remote_receipt"], "counts": counts})
    finally:
        if alpha is not None:
            alpha.close()
        if beta is not None:
            beta.close()
        gw.stop()
        orig.stop()


def _execute_mode_lifecycle(ctx, root, Daemon, McpSession, make_fixture_repo, free_port, ca, leaves):
    exec_root = root / "execute-mode"
    exec_root.mkdir(mode=0o700)
    gw = Daemon(ctx.daemon.tachi, exec_root / "gw", free_port())
    orig = Daemon(ctx.daemon.tachi, exec_root / "orig", free_port())
    gw.app_home.chmod(0o700)
    orig.app_home.chmod(0o700)
    repo = make_fixture_repo(exec_root)
    head = subprocess.check_output(
        ["git", "-C", str(repo), "rev-parse", "HEAD"], text=True, env=orig.env
    ).strip()
    for pr in (101, 102, 103):
        subprocess.run(
            ["git", "-C", str(repo), "update-ref", f"refs/pull/{pr}/head", head],
            check=True,
            env=orig.env,
        )

    fake_bin = exec_root / "bin"
    fake_bin.mkdir(mode=0o700)
    worker_runs_dir = exec_root / "worker-runs"
    worker_runs_dir.mkdir(mode=0o700)
    sibling_auth = worker_runs_dir / "sibling-run/runtime/home/.codex/auth.json"
    sibling_auth.parent.mkdir(parents=True)
    sibling_auth.write_text('{"fixture":"sibling-run"}', encoding="utf-8")
    codex_home = exec_root / "codex-home"
    codex_home.mkdir(mode=0o700)
    codex_auth_source = exec_root / "codex-auth-source.json"
    _private_text(codex_auth_source, json.dumps({"token": "dogfood-codex-fixture"}))
    (codex_home / "auth.json").symlink_to(codex_auth_source)
    gw.env["CODEX_HOME"] = str(codex_home)

    telemetry_events = []
    telemetry_lock = threading.Lock()
    telemetry_sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    telemetry_sock.bind(("127.0.0.1", 0))
    telemetry_port = telemetry_sock.getsockname()[1]
    telemetry_sock.listen(16)
    telemetry_stop = threading.Event()

    def _telemetry_loop():
        telemetry_sock.settimeout(0.2)
        while not telemetry_stop.is_set():
            try:
                conn, _ = telemetry_sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            with conn:
                data = conn.recv(65536).decode("utf-8", errors="replace").strip()
                if data:
                    with telemetry_lock:
                        for line in data.splitlines():
                            telemetry_events.append(json.loads(line))

    telemetry_thread = threading.Thread(target=_telemetry_loop, daemon=True)
    telemetry_thread.start()

    gw_key_path = leaves["server"]["private_key"]
    gw_db_path = str(gw.app_home / "global.db")

    fake_codex = fake_bin / "codex"
    # Exceeds the legacy 16 KiB receipt budget and exercises UTF-8/JSON escaping.
    expected_review = '审阅 "read-only"\n' * 1100 + "LGTM"
    fake_codex.write_text(
        f"""#!{sys.executable}
import json, os, socket, subprocess, sys

def probe_denied_read(path):
    try:
        with open(path, "rb") as fh:
            data = fh.read(16)
        return len(data) == 0
    except OSError:
        return True

def probe_denied_write(path):
    try:
        with open(path, "ab") as fh:
            fh.write(b"x")
        return False
    except OSError:
        return True

head_now = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
ev = {{
    "kind": "review_launch",
    "head": head_now,
    "has_tachi_home": "TACHI_HOME" in os.environ,
    "has_memory_db": "MEMORY_DB_PATH" in os.environ,
    "has_auth_snapshot": not probe_denied_read(os.path.join(os.environ["CODEX_HOME"], "auth.json")),
    "sibling_blocked": probe_denied_read({str(sibling_auth)!r}),
    "host_auth_blocked": probe_denied_read({str(codex_home / "auth.json")!r}),
    "host_auth_target_blocked": probe_denied_read({str(codex_auth_source)!r}),
    "key_blocked": probe_denied_read({gw_key_path!r}),
    "db_blocked": probe_denied_read({gw_db_path!r}),
    "worktree_ro": probe_denied_write(os.path.join(os.getcwd(), "README.md")),
}}
with socket.create_connection(("127.0.0.1", {telemetry_port}), timeout=5) as s:
    s.sendall((json.dumps(ev) + "\\n").encode("utf-8"))

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    rid = msg.get("id")
    if method == "initialize":
        print(json.dumps({{"jsonrpc": "2.0", "id": rid, "result": {{"ok": True}}}}), flush=True)
    elif method == "model/list":
        print(json.dumps({{"jsonrpc": "2.0", "id": rid, "result": {{"data": [{{"id": "gpt-6.2-sol", "model": "gpt-6.2-sol"}}, {{"id": "gpt-6.1-sol", "model": "gpt-6.1-sol"}}]}}}}) , flush=True)
    elif method == "thread/start":
        params = msg.get("params", {{}})
        model = params.get("model", "gpt-6.1-sol")
        effort = params.get("config", {{}}).get("model_reasoning_effort", "high")
        print(json.dumps({{"id": rid, "result": {{"thread": {{"id": "t-remote-1"}}, "model": model, "reasoningEffort": effort}}}}), flush=True)
    elif method == "turn/start":
        review_text = {expected_review!r}
        request = json.dumps(msg.get("params", {{}}))
        if "dogfood-long-review" in request:
            review_text = "r" * 65537
        elif "dogfood-private-review" in request:
            review_text = "<analysis>fixture reasoning</analysis>Final"
        print(json.dumps({{"id": rid, "result": {{"turn": {{"id": "turn-1"}}}}}}), flush=True)
        print(json.dumps({{"method": "item/agentMessage/delta", "params": {{"threadId": "t-remote-1", "turnId": "turn-1", "delta": review_text}}}}), flush=True)
        print(json.dumps({{"method": "item/completed", "params": {{"threadId": "t-remote-1", "turnId": "turn-1", "item": {{"type": "agentMessage", "phase": "final_answer", "text": review_text}}}}}}), flush=True)
        print(json.dumps({{"method": "turn/completed", "params": {{"threadId": "t-remote-1", "turn": {{"id": "turn-1", "status": "completed"}}}}}}), flush=True)
        break
""",
        encoding="utf-8",
    )
    fake_codex.chmod(0o700)
    gw.env["PATH"] = f"{fake_bin}:{gw.env.get('PATH', '/usr/bin:/bin')}"

    verify_script = exec_root / "verify-pr.py"
    verify_script.write_text(
        f"""#!{sys.executable}
import json, os, socket, sys, time

def probe_denied_read(path):
    try:
        with open(path, "rb") as fh:
            data = fh.read(16)
        return len(data) == 0
    except OSError:
        return True

def probe_denied_write(path):
    try:
        with open(path, "ab") as fh:
            fh.write(b"x")
        return False
    except OSError:
        return True

pr = int(os.environ["TACHI_REMOTE_PULL_REQUEST"])
sha = os.environ["TACHI_REMOTE_HEAD_SHA"]
repo = os.environ["TACHI_REMOTE_REPOSITORY"]
ev = {{
    "kind": f"verify_pr_{{pr}}",
    "pid": os.getpid(),
    "pr": pr,
    "sha": sha,
    "sibling_blocked": probe_denied_read({str(sibling_auth)!r}),
    "host_auth_blocked": probe_denied_read({str(codex_home / "auth.json")!r}),
    "host_auth_target_blocked": probe_denied_read({str(codex_auth_source)!r}),
    "has_tachi_home": "TACHI_HOME" in os.environ,
    "has_memory_db": "MEMORY_DB_PATH" in os.environ,
    "key_blocked": probe_denied_read({gw_key_path!r}),
    "db_blocked": probe_denied_read({gw_db_path!r}),
    "worktree_ro": probe_denied_write(os.path.join(os.getcwd(), "README.md")),
}}
with socket.create_connection(("127.0.0.1", {telemetry_port}), timeout=5) as s:
    s.sendall((json.dumps(ev) + "\\n").encode("utf-8"))

if pr == 101:
    print(json.dumps({{
        "status": "completed",
        "repository": repo,
        "pull_request": pr,
        "head_sha": sha,
        "receipt_url": f"https://github.com/{{repo}}/pull/{{pr}}#issuecomment-777001",
    }}), flush=True)
elif pr == 102:
    print(json.dumps({{
        "status": "completed",
        "repository": repo,
        "pull_request": pr,
        "head_sha": "0" * 40,
        "receipt_url": f"https://github.com/{{repo}}/pull/{{pr}}#issuecomment-777002",
    }}), flush=True)
elif pr == 103:
    time.sleep(30)
""",
        encoding="utf-8",
    )
    verify_script.chmod(0o700)

    domain = "dogfood:execute"
    gw_config = {
        "schema_version": "tachi.remote_gateway.v1",
        "agent_identity_id": "agent-mac",
        "host_id": "host-mac",
        "issuer_id": "issuer-exec-gw",
        "trust_domain": domain,
        "home": str(gw.app_home),
        "worker_runs_dir": str(worker_runs_dir),
        "bind": f"127.0.0.1:{gw.port}",
        "public_endpoint": f"https://localhost:{gw.port}",
        "certificate": leaves["server"]["certificate"],
        "private_key": leaves["server"]["private_key"],
        "peer_ca": str(ca),
        "execution_mode": "execute",
        "destinations": [{
            "repository": "owner/exec",
            "canonical_project": "e" * 64,
            "repo_root": str(repo),
            "allowed_jobs": ["review_revision", "verify_pr"],
            "review_profile": "codex_sol_review",
            "review_timeout_secs": 30,
            "verify_policy": "dgx2_acceptance_v1",
            "verify_command": [str(verify_script)],
            "verify_timeout_secs": 30,
            "resource_slot": "slot-exec-1",
            "max_concurrent_runs": 2,
            "lease_ttl_secs": 600,
        }],
        "peers": [{
            "agent_identity_id": "agent-cloud",
            "host_id": "host-cloud",
            "public_key_sha256": leaves["cloud"]["public_key_sha256"],
            "repositories": [{"repository": "owner/exec", "jobs": ["review_revision", "verify_pr"]}],
        }],
    }
    orig_config = {
        "schema_version": "tachi.remote_gateway.v1",
        "agent_identity_id": "agent-cloud",
        "host_id": "host-cloud",
        "issuer_id": "issuer-exec-orig",
        "trust_domain": domain,
        "home": str(orig.app_home),
        "origin_database": str(orig.app_home / "global" / "tachi-memory.db"),
        "bind": f"127.0.0.1:{orig.port}",
        "certificate": leaves["cloud"]["certificate"],
        "private_key": leaves["cloud"]["private_key"],
        "peer_ca": str(ca),
        "peers": [{
            "agent_identity_id": "agent-mac",
            "host_id": "host-mac",
            "public_key_sha256": leaves["server"]["public_key_sha256"],
            "endpoint": f"https://localhost:{gw.port}",
            "outbound": [{
                "repository": "owner/exec",
                "canonical_project": "",
                "jobs": ["review_revision", "verify_pr"],
            }],
        }],
    }
    gw_path = exec_root / "gateway.json"
    orig_path = exec_root / "origin.json"
    _private_text(gw_path, json.dumps(gw_config))
    orig.start()
    try:
        source = McpSession(orig.url, {"X-Tachi-Workspace-Root": str(repo),
                                       "X-Tachi-Agent-Identity": "agent-cloud"})
        lease = (datetime.now(timezone.utc) + timedelta(minutes=10)).isoformat().replace("+00:00", "Z")
        ok, claim, raw = source.call("tachi_task", action="claim", claim_scope=["src/main.rs"],
            claim_mode="read_only", claim_role="reviewer", worktree_path=str(repo),
            expected_head=head, lease_expires_at=lease, issue_ref="owner/exec#rev")
        ctx.require("execute-mode origin obtains WorkClaim", ok, claim if ok else raw)
        with closing(sqlite3.connect(orig.app_home / "global" / "tachi-memory.db")) as conn:
            orig_project = conn.execute("SELECT canonical_project FROM session_claims WHERE claim_id=?",
                                        (claim["claim_id"],)).fetchone()[0]
        orig_config["peers"][0]["outbound"][0]["canonical_project"] = orig_project
        _private_text(orig_path, json.dumps(orig_config))

        _start_gateway(ctx, gw, gw_path)

        orig_cli = partial(_origin_cli, ctx, orig, orig_path, "execute-mode")

        def poll_until(step, sub_id, predicate, timeout=15.0):
            deadline = time.monotonic() + timeout
            last = None
            while time.monotonic() < deadline:
                last = orig_cli(step, "status", "--submission", sub_id, "--reconcile")
                if predicate(last):
                    return last
                time.sleep(0.15)
            return last

        now = datetime.now(timezone.utc).replace(microsecond=0)
        # 1. A3: review_revision executes once, isolates env, and cleans up.
        review_req = exec_root / "job-review.json"
        _private_text(review_req, json.dumps({
            "kind": "tachi.remote_job/v1",
            "sender": "agent-cloud",
            "recipient": "agent-mac",
            "trust_domain": domain,
            "idempotency_key": "exec-review-1",
            "nonce": "exec-review-nonce-1",
            "issued_at": now.isoformat().replace("+00:00", "Z"),
            "expires_at": (now + timedelta(minutes=10)).isoformat().replace("+00:00", "Z"),
            "repository": "owner/exec",
            "head_sha": head,
            "origin_claim": {"claim_id": claim["claim_id"], "transition_version": claim["transition_version"]},
            "job": "review_revision",
            "question": "Check remote review execution.",
        }))
        rev_sub = orig_cli("review", "submit", "--request", str(review_req))
        rev_done = poll_until(
            "review completion", rev_sub["submission_id"],
            lambda s: s["current_state"] == "completed"
            and any(r["fact"] == "cleanup" for r in s["remote_receipt"]["metadata"][_PROVENANCE]["receipts"]),
        )
        rev_facts = [r["fact"] for r in rev_done["remote_receipt"]["metadata"][_PROVENANCE]["receipts"]]
        gw.stop()
        _start_gateway(ctx, gw, gw_path)
        recovered = orig_cli("review after restart", "status", "--submission", rev_sub["submission_id"], "--reconcile")
        ctx.check("origin reads the complete UTF-8 review after cleanup and gateway restart",
                  rev_done.get("review_output") == recovered.get("review_output") == expected_review,
                  {"state": recovered["current_state"], "facts": rev_facts,
                   "returned_bytes": len(recovered.get("review_output", "").encode())})
        with closing(_client(ca, gw.port, leaves["cloud"])) as client:
            _, legacy = _rpc(client, "GetTask", {"id": rev_done["remote_task_id"]})
            _, listed = _rpc(client, "ListTasks", {},
                             headers={**_RPC_HEADERS, "Tachi-Include-Review-Output": "1"})
        cached = orig_cli("offline review", "status", "--submission", rev_sub["submission_id"])
        ctx.check("receipt reads and listing keep review text out of lifecycle history",
                  legacy.get("result") == cached["remote_receipt"] == recovered["remote_receipt"]
                  and "review_output" not in cached and "artifacts" not in cached["remote_receipt"]
                  and listed.get("result", {}).get("tasks") == [cached["remote_receipt"]],
                  {"task_id": rev_done["remote_task_id"]})
        # Replay must not launch a second worker.
        _ = orig_cli("review replay", "submit", "--request", str(review_req))
        with telemetry_lock:
            launches = [e for e in telemetry_events if e.get("kind") == "review_launch"]
        ctx.check("A3 review_revision executes once, sandboxes gateway secrets/DB, snapshots auth, and records completed+cleanup",
                  rev_done["current_state"] == "completed"
                  and rev_facts == ["received", "admitted", "started", "completed", "cleanup"]
                  and len(launches) == 1
                  and launches[0]["head"] == head
                  and launches[0]["has_auth_snapshot"]
                  and launches[0]["sibling_blocked"]
                  and launches[0]["host_auth_blocked"]
                  and launches[0]["host_auth_target_blocked"]
                  and launches[0]["key_blocked"]
                  and launches[0]["db_blocked"]
                  and launches[0]["worktree_ro"]
                  and not launches[0]["has_tachi_home"]
                  and not launches[0]["has_memory_db"],
                  {"state": rev_done["current_state"], "facts": rev_facts, "launches": launches})

        for question, reason in [("dogfood-long-review", "review_output_too_large"),
                                 ("dogfood-private-review", "review_output_withheld")]:
            job = {**json.loads(review_req.read_text()), "question": question,
                   "idempotency_key": question, "nonce": f"nonce-{question}"}
            request_path = exec_root / f"{question}.json"
            _private_text(request_path, json.dumps(job))
            submitted = orig_cli(question, "submit", "--request", str(request_path))
            finished = poll_until(question, submitted["submission_id"],
                                  lambda row: row["current_state"] in ("failed", "completed"))
            receipts = finished["remote_receipt"]["metadata"][_PROVENANCE]["receipts"]
            failure = next((row["detail"] for row in receipts if row["fact"] == "failed"), {})
            ctx.check(f"remote review returns {reason} without publishing the text",
                      finished["current_state"] == "failed" and failure.get("error_class") == reason
                      and "review_output" not in finished, failure)

        # 2. A5 positive: verify_pr records authoritative exact-head GitHub receipt URL.
        v_ok_req = exec_root / "job-verify-ok.json"
        _private_text(v_ok_req, json.dumps({
            "kind": "tachi.remote_job/v1",
            "sender": "agent-cloud",
            "recipient": "agent-mac",
            "trust_domain": domain,
            "idempotency_key": "exec-verify-ok",
            "nonce": "exec-verify-nonce-ok",
            "issued_at": now.isoformat().replace("+00:00", "Z"),
            "expires_at": (now + timedelta(minutes=10)).isoformat().replace("+00:00", "Z"),
            "repository": "owner/exec",
            "head_sha": head,
            "origin_claim": {"claim_id": claim["claim_id"], "transition_version": claim["transition_version"]},
            "job": "verify_pr",
            "pull_request": 101,
        }))
        v_ok_sub = orig_cli("exact-head verification", "submit", "--request", str(v_ok_req))
        v_ok_done = poll_until(
            "exact-head verification", v_ok_sub["submission_id"],
            lambda s: s["current_state"] == "completed"
            and any(r["fact"] == "cleanup" for r in s["remote_receipt"]["metadata"][_PROVENANCE]["receipts"]),
        )
        v_ok_receipts = v_ok_done["remote_receipt"]["metadata"][_PROVENANCE]["receipts"]
        v_ok_term = next((r for r in v_ok_receipts if r["fact"] == "completed"), {})
        with telemetry_lock:
            v_ok_events = [e for e in telemetry_events if e.get("kind") == "verify_pr_101"]
            v_env = v_ok_events[-1] if v_ok_events else {}
        ctx.check("A5 verify_pr binds exact-head GitHub receipt_url with sandboxed secrets and zero memory env",
                  v_ok_done["current_state"] == "completed"
                  and "review_output" not in v_ok_done
                  and v_ok_term.get("detail", {}).get("external_ref") == "https://github.com/owner/exec/pull/101#issuecomment-777001"
                  and v_env.get("key_blocked") and v_env.get("db_blocked") and v_env.get("worktree_ro")
                  and v_env.get("sibling_blocked")
                  and v_env.get("host_auth_blocked")
                  and v_env.get("host_auth_target_blocked")
                  and not v_env.get("has_tachi_home") and not v_env.get("has_memory_db"),
                  {"state": v_ok_done["current_state"], "receipts": v_ok_receipts, "env": v_env})

        # Send to the gateway directly so an origin cache hit cannot satisfy the replay check.
        gw.stop()
        _start_gateway(ctx, gw, gw_path)
        with closing(_client(ca, gw.port, leaves["cloud"])) as client:
            status, replay = _rpc(client, "SendMessage", _message(json.loads(v_ok_req.read_text())))
        ctx.check("completed verify_pr replay after gateway restart returns the same receipt",
                  status == 200 and replay.get("result", {}).get("task") == v_ok_done["remote_receipt"],
                  {"status": status, "replay": replay})

        # 3. A5 negative: exit-0 with mismatched head_sha must fail closed, never completed.
        v_bad_req = exec_root / "job-verify-bad.json"
        _private_text(v_bad_req, json.dumps({
            "kind": "tachi.remote_job/v1",
            "sender": "agent-cloud",
            "recipient": "agent-mac",
            "trust_domain": domain,
            "idempotency_key": "exec-verify-bad",
            "nonce": "exec-verify-nonce-bad",
            "issued_at": now.isoformat().replace("+00:00", "Z"),
            "expires_at": (now + timedelta(minutes=10)).isoformat().replace("+00:00", "Z"),
            "repository": "owner/exec",
            "head_sha": head,
            "origin_claim": {"claim_id": claim["claim_id"], "transition_version": claim["transition_version"]},
            "job": "verify_pr",
            "pull_request": 102,
        }))
        v_bad_sub = orig_cli("mismatched-head verification", "submit", "--request", str(v_bad_req))
        v_bad_done = poll_until(
            "mismatched-head verification", v_bad_sub["submission_id"],
            lambda s: s["current_state"] == "failed"
            and any(r["fact"] == "cleanup" for r in s["remote_receipt"]["metadata"][_PROVENANCE]["receipts"]),
        )
        v_bad_term = [r for r in v_bad_done["remote_receipt"]["metadata"][_PROVENANCE]["receipts"] if r["fact"] == "failed"][0]
        ctx.check("A5 verify_pr rejects mismatched head_sha receipt as failed",
                  v_bad_done["current_state"] == "failed"
                  and v_bad_term["detail"]["error_class"] == "invalid_external_receipt",
                  v_bad_term)

        # 4. A4 live cancellation: cancel_requested -> kill/reap process group -> canceled + cleanup.
        v_slow_req = exec_root / "job-verify-slow.json"
        _private_text(v_slow_req, json.dumps({
            "kind": "tachi.remote_job/v1",
            "sender": "agent-cloud",
            "recipient": "agent-mac",
            "trust_domain": domain,
            "idempotency_key": "exec-verify-slow",
            "nonce": "exec-verify-nonce-slow",
            "issued_at": now.isoformat().replace("+00:00", "Z"),
            "expires_at": (now + timedelta(minutes=10)).isoformat().replace("+00:00", "Z"),
            "repository": "owner/exec",
            "head_sha": head,
            "origin_claim": {"claim_id": claim["claim_id"], "transition_version": claim["transition_version"]},
            "job": "verify_pr",
            "pull_request": 103,
        }))
        v_slow_sub = orig_cli("slow verification", "submit", "--request", str(v_slow_req))
        deadline = time.monotonic() + 10.0
        slow_pid = None
        while time.monotonic() < deadline:
            with telemetry_lock:
                hits = [e for e in telemetry_events if e.get("kind") == "verify_pr_103"]
            if hits:
                slow_pid = int(hits[-1]["pid"])
                break
            time.sleep(0.05)
        ctx.require("A4 slow verify_pr process started", slow_pid is not None, "slow verify_pr telemetry missing")
        cancel_resp = orig_cli("slow verification", "cancel", "--submission", v_slow_sub["submission_id"])
        cancel_facts = [r["fact"] for r in cancel_resp["remote_receipt"]["metadata"][_PROVENANCE]["receipts"]]
        v_slow_done = poll_until(
            "canceled verification", v_slow_sub["submission_id"],
            lambda s: s["current_state"] == "canceled"
            and any(r["fact"] == "cleanup" for r in s["remote_receipt"]["metadata"][_PROVENANCE]["receipts"]),
        )
        done_facts = [r["fact"] for r in v_slow_done["remote_receipt"]["metadata"][_PROVENANCE]["receipts"]]
        process_dead = False
        try:
            os.kill(slow_pid, 0)
        except ProcessLookupError:
            process_dead = True
        ctx.check("A4 live CancelTask transitions working -> cancel_requested -> canceled+cleanup and reaps child",
                  "cancel_requested" in cancel_facts
                  and v_slow_done["current_state"] == "canceled"
                  and done_facts == ["received", "admitted", "started", "cancel_requested", "canceled", "cleanup"]
                  and process_dead,
                  {"cancel_facts": cancel_facts, "done_facts": done_facts, "process_dead": process_dead})

        # Count after both later jobs settle so queued duplicate launches are observable.
        with telemetry_lock:
            launches = sum(e.get("kind") == "verify_pr_101" for e in telemetry_events)
        with closing(sqlite3.connect(gw_db_path)) as conn:
            runs = conn.execute("SELECT envelope_id, local_run_id FROM a2a_remote_runs "
                                "WHERE job='verify_pr' AND pull_request=101").fetchall()
        ctx.check("completed verify_pr replay preserves one launch and the original persisted run",
                  launches == 1 and runs == [(v_ok_done["remote_task_id"],
                                              v_ok_done["remote_receipt"]["metadata"][_PROVENANCE]["local_run_id"])],
                  {"launches": launches, "runs": runs})
    finally:
        telemetry_stop.set()
        telemetry_sock.close()
        gw.stop()
        orig.stop()


def register_scenarios(scenario, Daemon, free_port, McpSession, make_fixture_repo):
    @scenario("signed-presence", "remote-admission", shared_daemon=False)
    def signed_presence_is_expiring_advice(ctx):
        # Keep the private socket address below the macOS sockaddr_un limit.
        with ExitStack() as stack:
            root = Path(stack.enter_context(tempfile.TemporaryDirectory(dir="/tmp"))).resolve()

            def participant(name):
                location = root / name
                local = Daemon(ctx.daemon.tachi, location, free_port())
                local.app_home.chmod(0o700)
                repo = make_fixture_repo(location)
                stack.callback(local.stop)
                local.start()
                session = McpSession(local.url, {"X-Tachi-Workspace-Root": str(repo),
                                                  "X-Tachi-Agent-Identity": name})
                ok, reply, raw = session.call("tachi_memory", action="briefing", compact=True, format="json")
                binding = reply["binding"] if ok else {}
                ctx.require(f"presence {name} is bound to its own fixture", ok and
                            binding.get("session_project") == binding.get("effective_named_project")
                            and Path(binding["resolved_named_path"]) == repo / ".tachi/tachi-memory.db"
                            and Path(binding["global_path"]).is_relative_to(local.app_home), raw[:120])
                # The gateway and MCP daemon have separate processes and logs.
                gw = Daemon(ctx.daemon.tachi, location, free_port(), reopen=True)
                gw.log = location / "gateway.log"
                stack.callback(gw.stop)
                return session, repo, binding, gw, local

            source, repo, src, gateway, _ = participant("author")
            reader, checkout, dest, importer, daemon = participant("reader")
            project, local = src["session_project"], dest["session_project"]
            head = subprocess.check_output(["git", "-C", repo, "rev-parse", "HEAD"], text=True).strip()
            lease = (datetime.now(timezone.utc) + timedelta(minutes=5)).isoformat().replace("+00:00", "Z")
            ok, claim, raw = source.call("tachi_task", action="claim", claim_scope=["private-file"],
                claim_mode="read_only", claim_role="reviewer", worktree_path=str(repo),
                expected_head=head, lease_expires_at=lease)
            ctx.require("presence fixture opens a project-owned claim", ok and project != local, raw[:200])
            ca, leaves = _pki(ctx, gateway, root / "pki")

            def serve(gw, name, other, binding, **grant):
                config = root / (name + ".json")
                leaf = leaves[name]
                _private_text(config, json.dumps({
                    "schema_version": "tachi.remote_gateway.v1", "agent_identity_id": "gw-" + name,
                    "host_id": name, "issuer_id": "owner", "trust_domain": "crew",
                    "home": str(gw.app_home), "origin_database": binding["global_path"],
                    "bind": f"127.0.0.1:{gw.port}", "peer_ca": str(ca),
                    "certificate": leaf["certificate"], "private_key": leaf["private_key"],
                    "peers": [{"agent_identity_id": "gw-" + other, "host_id": other,
                               "public_key_sha256": leaves[other]["public_key_sha256"], **grant}],
                }))
                _start_gateway(ctx, gw, config)
                return config

            export = serve(gateway, "server", "cloud", src, presence_export=[project])
            receive = serve(importer, "cloud", "server", dest, endpoint=f"https://localhost:{gateway.port}",
                            presence_import=[{"local_project": local, "remote_project": project}])
            snapshot = _origin_cli(ctx, importer, receive, "signed presence", "mapped project", "presence",
                                   "--peer", "gw-server", "--project", local)
            rows = snapshot["claims"]
            ctx.require("signed projection omits paths, scope and transport credentials",
                        snapshot["advisory"] and snapshot["canonical_project"] == project
                        and snapshot["local_project"] == local and len(rows) == 1
                        and rows[0]["agent_identity_id"] == "author" and rows[0]["claim_id"] == claim["claim_id"]
                        and rows[0]["expected_head"] == head and "private-file" not in json.dumps(snapshot)
                        and str(root) not in json.dumps(snapshot) and "public_key_sha256" not in json.dumps(snapshot),
                        snapshot)

            def board():
                ok, data, raw = reader.call("tachi_task", action="board", format="json")
                ctx.require("project board can read signed presence", ok, raw[:180])
                return data

            receipt, = [json.loads(p.read_text()) for p in daemon.app_home.glob("daemon-*.pid")]
            ctx.require("peer publication capability belongs to this isolated reader daemon",
                        receipt["pid"] == daemon.process.pid and receipt["port"] == daemon.port
                        and receipt["global_db"] == dest["global_path"], daemon.port)

            def peer(**options):
                reader.headers.update({"X-Tachi-Owner-Tool": "peer_query",
                                       "X-Tachi-Internal-Proxy-Token": receipt["internal_proxy_token"]})
                try:
                    return reader.call("peer_query", noun="presence", **options)
                finally:
                    del reader.headers["X-Tachi-Owner-Tool"], reader.headers["X-Tachi-Internal-Proxy-Token"]

            ok, _, raw = peer()
            ctx.require("binding alone cannot import another host's claims", ok and
                        "remote_presence" not in raw and "remote_presence" not in board(), raw[:150])
            local_head = subprocess.check_output(["git", "-C", checkout, "rev-parse", "HEAD"], text=True).strip()
            ok, local_claim, raw = reader.call("tachi_task", action="claim", claim_scope=["README.md"],
                claim_mode="read_only", claim_role="reviewer", worktree_path=str(checkout),
                expected_head=local_head, lease_expires_at=lease)
            ctx.require("reader holds its own local claim before federated reads", ok, raw[:200])
            view = board()
            ok, peers, raw = peer()
            ctx.require("board and peer_query keep the remote claim outside local ownership",
                        ok and view.get("remote_presence", {}).get("claims") == rows
                        and peers["result"].get("remote_presence", {}).get("claims") == rows
                        and claim["claim_id"] not in json.dumps(view["work_read_model"])
                        and claim["claim_id"] not in json.dumps(peers["result"]["board"]), [view, raw[:200]])
            ok, targeted, raw = peer(target_session_client="author")
            ctx.require("local target never receives the federated board", ok and "remote_presence" not in raw, targeted)
            ok, _, raw = reader.call("tachi_task", action="board", issue_ref="example/repo#7", format="json")
            ctx.require("filtered boards do not broaden a query to all remote work",
                        ok and "remote_presence" not in raw, raw[:140])
            ok, filtered, raw = reader.call("tachi_task", action="board", pr_ref="example/repo#7", format="json")
            ctx.check("a PR selector without matches cannot expose a project-wide observation",
                      ok and filtered["work_read_model"]["scope"]["selection"] == "unavailable"
                      and "remote_presence" not in raw, raw[:140])
            ok, _, raw = reader.call("tachi_task", action="board", format="markdown")
            ctx.require("the human-readable board labels the advisory separately", ok
                        and "remote_presence" in raw and claim["claim_id"] in raw, raw[:140])

            def identity(name):
                return {"agent_identity_id": "gw-" + name, "host_id": name,
                        "public_key_sha256": leaves[name]["public_key_sha256"]}

            challenge = {"source": identity("server"), "recipient": identity("cloud"), "trust_domain": "crew",
                         "schema_version": "tachi.presence_sync/v1", "nonce": str(uuid.uuid4()),
                         "canonical_project": project}
            with closing(_client(ca, gateway.port, leaves["cloud"])) as client:
                _, health = _request(client)

                def pull(key):
                    return _request(client, "/presence", {"Content-Type": "application/json"}, "POST",
                                    json.dumps({**challenge, "canonical_project": key}))
                status, signed = pull(project)
                ctx.require("export binds the requested project to its explicit grant",
                            status == 200 and signed["snapshot"]["challenge"] == challenge
                            and pull(local)[0] == 403, status)

            # The enrolled TLS leaf alone must not make an old signed observation current.
            def recorded(request):
                if amend:
                    signed["snapshot"]["challenge"] = request
                return signed

            port = free_port()
            mock, thread, count = _pin_endpoint(ca, leaves["server"], port, health, presence=recorded)
            try:
                cfg = json.loads(receive.read_text())
                cfg["peers"][0]["endpoint"] = f"https://localhost:{port}"
                fixture = root / "replay.json"
                _private_text(fixture, json.dumps(cfg))
                for amend, label in enumerate(("replay", "tampered signed challenge")):
                    rejected = _run(ctx, importer, label, [str(importer.tachi), "a2a", "remote", "presence",
                                    "--peer", "gw-server", "--config", str(fixture), "--project", local])
                    ctx.require(f"presence rejects {label} after mTLS and a successful health check",
                                count.get("posts") == amend + 1 and rejected.returncode != 0
                                and not rejected.stdout and "remote presence unavailable" in _output(rejected),
                                [count, _output(rejected)[:140]])
            finally:
                mock.shutdown()
                mock.server_close()
                thread.join(timeout=5)
            gateway.stop()
            ctx.require("offline issuer gives unknown, never a cached board",
                        board()["remote_presence"] == {"status": "unknown", "advisory": True}, "source stopped")
            _start_gateway(ctx, gateway, export)
            ctx.require("reconnect obtains fresh evidence for the original claim",
                        board()["remote_presence"]["claims"] == rows, claim["claim_id"])
            importer.stop()
            original = json.loads(receive.read_text())
            unrelated = json.loads(receive.read_text())
            unrelated["peers"][0]["presence_import"][0]["local_project"] = "unrelated"
            _private_text(receive, json.dumps(unrelated))
            _start_gateway(ctx, importer, receive)
            ctx.require("unmapped projects keep their original response shape",
                        "remote_presence" not in board(), "different grant")
            importer.stop()
            del unrelated["peers"][0]["presence_import"]
            _private_text(receive, json.dumps(unrelated))
            _start_gateway(ctx, importer, receive)
            ok, explicit, raw = reader.call("tachi_task", action="board", project=local, format="json")
            peer_ok, _, peer_raw = peer()
            ctx.check("disabling the last import removes the prior socket and advisory",
                      ok and explicit["work_read_model"]["scope"]["project"] == local
                      and explicit["work_read_model"]["available"] and peer_ok
                      and not (importer.app_home / "presence.sock").exists()
                      and "remote_presence" not in raw and "remote_presence" not in peer_raw, raw[:140])
            importer.stop()
            _private_text(receive, json.dumps(original))
            _start_gateway(ctx, importer, receive)
            ok, _, raw = source.call("tachi_task", action="release", claim_id=claim["claim_id"],
                                     transition_version=claim["transition_version"])
            ctx.require("released claims are absent from the next signed observation",
                        ok and board()["remote_presence"]["claims"] == [], raw[:150])
            with closing(_client(ca, gateway.port, leaves["cloud"])) as client:
                _, health = _request(client)
                _origin_cli(ctx, gateway, export, "signed presence", "key retirement", "revoke",
                            "--admission", health["peer"]["admission_id"])
            ctx.require("revoked issuer access gives unknown without affecting the local board",
                        board()["remote_presence"] == {"status": "unknown", "advisory": True}, "revoked")
            ok, _, raw = reader.call("tachi_task", action="release", claim_id=local_claim["claim_id"],
                                     transition_version=local_claim["transition_version"])
            ctx.require("releasing the local claim also removes advisory access", ok
                        and "remote_presence" not in board() and "remote_presence" not in peer()[2], raw[:150])
        ctx.done()

    @scenario("remote-admission", "a2a-remote", "identity", shared_daemon=False)
    def remote_admission_enforces_tls_identity_and_revocation(ctx):
        root = ctx.daemon.home / f"remote-admission-{ctx.tag}"
        root.mkdir(mode=0o700)
        gateway = Daemon(ctx.daemon.tachi, root / "gateway", free_port())
        origin = Daemon(ctx.daemon.tachi, root / "origin", free_port())
        gateway.app_home.chmod(0o700)
        origin.app_home.chmod(0o700)
        ca, leaves = _pki(ctx, gateway, root / "pki")
        domain = "dogfood:remote"
        peers = [("cloud", "agent-cloud", "host-cloud"),
                 ("second", "agent-second", "host-second"),
                 ("expired", "agent-expired", "host-expired")]
        gateway_config = {
            "schema_version": "tachi.remote_gateway.v1", "agent_identity_id": "agent-mac",
            "host_id": "host-mac", "issuer_id": "issuer-dogfood", "trust_domain": domain,
            "home": str(gateway.app_home), "bind": f"127.0.0.1:{gateway.port}",
            "public_endpoint": f"https://localhost:{gateway.port}",
            "certificate": leaves["server"]["certificate"],
            "private_key": leaves["server"]["private_key"], "peer_ca": str(ca),
            "peers": [{"agent_identity_id": identity, "host_id": host,
                       "public_key_sha256": leaves[name]["public_key_sha256"],
                       "repositories": [{"repository": repo, "jobs": ["review_revision", "verify_pr"]}
                                        for repo in ("owner/example", "owner/other")]}
                      for name, identity, host in peers],
        }
        origin_config = {
            **gateway_config, "agent_identity_id": "agent-cloud", "host_id": "host-cloud",
            "issuer_id": "issuer-origin", "home": str(origin.app_home),
            "bind": f"127.0.0.1:{origin.port}", "certificate": leaves["cloud"]["certificate"],
            "private_key": leaves["cloud"]["private_key"],
            "peers": [{"agent_identity_id": "agent-mac", "host_id": "host-mac",
                       "public_key_sha256": leaves["server"]["public_key_sha256"],
                       "endpoint": f"https://localhost:{gateway.port}"}],
        }
        gateway_path, origin_path = root / "gateway.json", root / "origin.json"
        _private_text(gateway_path, json.dumps(gateway_config))
        _private_text(origin_path, json.dumps(origin_config))
        db = gateway.app_home / "global.db"
        clients = []
        pin_server = pin_thread = None

        def connection(leaf):
            client = _client(ca, gateway.port, leaf)
            clients.append(client)
            return client

        def cli(daemon, action, config, *args):
            return _run(ctx, daemon, f"remote {action} completes",
                        [str(daemon.tachi), "a2a", "remote", action, "--config", str(config), *args])

        def health(client, identity, host):
            status, payload = _request(client)
            ctx.require(f"authenticated health for {identity}", status == 200
                        and isinstance(payload, dict), {"status": status, "body": payload})
            peer = payload.get("peer", {})
            ctx.require(f"health binds enrolled identity {identity}",
                        payload.get("schema_version") == "tachi.remote_admission.v1"
                        and payload.get("gateway") == {"agent_identity_id": "agent-mac",
                            "host_id": "host-mac", "trust_domain": domain}
                        and peer.get("agent_identity_id") == identity and peer.get("host_id") == host
                        and peer.get("verification_method") == "mtls-peer"
                        and peer.get("verification_version") == "v1"
                        and bool(peer.get("admission_id")) and bool(peer.get("connection_id"))
                        and payload.get("execution") == "unavailable", payload)
            return payload

        try:
            # Initialize the isolated store without an ordinary daemon, then
            # leave a legacy replay job that ordinary startup would quarantine.
            # Admission/revocation must not run that unrelated maintenance work.
            initialize = cli(gateway, "revoke", gateway_path, "--admission", "absent-admission")
            ctx.require("remote command initializes its isolated store", db.is_file()
                        and initialize.returncode != 0, _output(initialize))
            marker = ("remote-must-not-replay", '{"schema":"tachi.admitted_mcp_ingest.v1"}',
                      "auto_ingest_job", "2000-01-01T00:00:00.000Z")
            with closing(sqlite3.connect(db)) as conn:
                conn.execute("INSERT INTO processed_events (event_hash,event_id,worker,created_at) "
                             "VALUES (?,?,?,?)", marker)
                conn.commit()
            _start_gateway(ctx, gateway, gateway_path)
            # Give ordinary startup replay time to act before checking isolation.
            time.sleep(0.5)
            before = _snapshot(db)
            for label, leaf in (("missing client certificate", None),
                                ("same-CA unenrolled key", leaves["unenrolled"]),
                                ("enrolled but expired certificate", leaves["expired"])):
                client = connection(leaf)
                denied, evidence = _refused(client)
                client.close()
                after = _snapshot(db)
                ctx.check(f"{label} is denied before admission", denied and after == before,
                          {**evidence, "durable_admissions_unchanged": after == before})
                before = after

            alpha = connection(leaves["cloud"])
            alpha_health = health(alpha, "agent-cloud", "host-cloud")
            alpha_socket = alpha.sock
            ctx.require("authenticated connection uses TLS 1.3 keep-alive",
                        alpha_socket is not None and alpha_socket.version() == "TLSv1.3",
                        alpha_socket.version() if alpha_socket else "connection closed")
            beta = connection(leaves["second"])
            beta_health = health(beta, "agent-second", "host-second")
            status, spoofed = _request(alpha, headers={"X-Tachi-Agent-Identity": "agent-second",
                "X-Tachi-Host-Identity": "host-second", "X-Tachi-Internal-Proxy-Token": "spoofed"})
            ctx.check("another client and spoofed headers cannot replace the TLS principal",
                      status == 200 and spoofed == alpha_health
                      and alpha.sock is alpha_socket
                      and alpha_health["peer"]["admission_id"] != beta_health["peer"]["admission_id"]
                      and alpha_health["peer"]["connection_id"] != beta_health["peer"]["connection_id"],
                      {"first": alpha_health["peer"], "second": beta_health["peer"], "spoofed": spoofed})
            reconnect = connection(leaves["cloud"])
            resumed = health(reconnect, "agent-cloud", "host-cloud")
            ctx.check("reconnect creates a fresh connection-bound admission",
                      all(resumed["peer"][key] != alpha_health["peer"][key]
                          for key in ("admission_id", "connection_id")), resumed["peer"])
            reconnect.close()
            mcp_client = connection(leaves["second"])
            status, response = _request(mcp_client, "/mcp", {"Content-Type": "application/json"}, "POST",
                json.dumps({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}))
            ctx.check("remote gateway does not expose local MCP", status == 404,
                      {"status": status, "body": response})
            mcp_client.close()

            result = cli(origin, "probe", origin_path, "--peer", "agent-mac")
            ctx.require("real CLI probe reaches the enrolled gateway", result.returncode == 0,
                        _output(result))
            probed = json.loads(result.stdout)
            ctx.check("CLI probe returns the authenticated principal and unavailable execution",
                      probed.get("peer", {}).get("agent_identity_id") == "agent-cloud"
                      and probed.get("execution") == "unavailable", probed)

            pin_port = free_port()
            pin_payload = {**alpha_health, "peer": {**alpha_health["peer"],
                           "admission_id": "pin-control", "connection_id": "pin-control"}}
            pin_server, pin_thread, counts = _pin_endpoint(ca, leaves["server"], pin_port, pin_payload)
            pin_config = {**origin_config, "peers": [{**origin_config["peers"][0],
                          "endpoint": f"https://localhost:{pin_port}"}]}
            pin_path = root / "pin-control.json"
            _private_text(pin_path, json.dumps(pin_config))
            result = cli(origin, "probe", pin_path, "--peer", "agent-mac")
            ctx.require("pin test endpoint passes its positive control", result.returncode == 0
                        and counts["requests"] == 1, _output(result))
            pin_config["peers"][0]["public_key_sha256"] = leaves["second"]["public_key_sha256"]
            _private_text(pin_path, json.dumps(pin_config))
            result = cli(origin, "probe", pin_path, "--peer", "agent-mac")
            ctx.check("wrong destination SPKI is refused before any HTTP request",
                      result.returncode != 0 and counts["requests"] == 1,
                      {"returncode": result.returncode, "http_requests": counts["requests"],
                       "output": _output(result)})

            dgx_request, dgx_task = _remote_tasks(ctx, gateway, ca, leaves, alpha, beta, db)

            # Origin crash recovery intentionally spans the durable reservation.
            # Do not leave the separate revocation controls idle past the
            # gateway's bounded header wait; admit live controls afterward.
            alpha.close()
            beta.close()
            _origin_submissions(ctx, origin, origin_config, origin_path, gateway, ca, leaves,
                                root, McpSession, make_fixture_repo, free_port)
            alpha = connection(leaves["cloud"])
            alpha_health = health(alpha, "agent-cloud", "host-cloud")
            alpha_socket = alpha.sock
            beta = connection(leaves["second"])
            beta_health = health(beta, "agent-second", "host-second")

            before_revoke = _snapshot(db)
            result = cli(gateway, "revoke", gateway_path, "--admission", alpha_health["peer"]["admission_id"])
            ctx.require("operator CLI appends mTLS key revocation", result.returncode == 0
                        and json.loads(result.stdout).get("scope") == "mtls-peer-key", _output(result))
            ctx.require("revocation check retains the original live TLS connection",
                        alpha.sock is alpha_socket, "same socket before post-revocation request")
            denied, evidence = _refused(alpha)
            ctx.check("revoked key loses authority on an existing keep-alive connection", denied, evidence)
            task_rows = _remote_task_rows(db)
            rpc_status, rpc_denial = _rpc(alpha, "ListTasks", {})
            ctx.check("revocation also removes RPC read and submission authority",
                      rpc_status == 403 and _remote_task_rows(db) == task_rows, rpc_denial)
            fresh = connection(leaves["cloud"])
            denied, evidence = _refused(fresh)
            fresh.close()
            ctx.check("revoked key cannot acquire a new connection admission", denied, evidence)
            unaffected = health(beta, "agent-second", "host-second")
            ctx.check("revocation leaves a different enrolled key usable", unaffected == beta_health,
                      unaffected["peer"])
            after_revoke = _snapshot(db)
            unchanged = all(after_revoke[table] == before_revoke[table] for table in (
                "identity_admissions", "identity_admission_verification_receipts"))
            revocations = "identity_admission_verification_revocations"
            added = [row for row in after_revoke[revocations] if row not in before_revoke[revocations]]
            ctx.check("revocation preserves append-only admissions and receipts",
                      unchanged and len(added) == 1
                      and added[0][1] == alpha_health["peer"]["admission_id"],
                      {"history_unchanged": unchanged, "new_revocations": len(added)})
            with closing(sqlite3.connect(f"{db.as_uri()}?mode=ro", uri=True)) as conn:
                retained = conn.execute("SELECT event_hash,event_id,worker,created_at "
                                        "FROM processed_events WHERE event_hash=?", (marker[0],)).fetchall()
            ctx.check("gateway and revoke do not replay unrelated background jobs",
                      retained == [marker], {"unchanged_pending_job": retained == [marker]})

            for client in clients:
                client.close()
            gateway.stop()
            _start_gateway(ctx, gateway, gateway_path)
            resumed = connection(leaves["second"])
            _, readback = _rpc(resumed, "GetTask", {"id": dgx_task["id"], "historyLength": 0})
            _, replay = _rpc(resumed, "SendMessage", _message(dgx_request, "restart-replay"))
            ctx.check("gateway restart retains exact task receipts and replay identity",
                      readback.get("result") == dgx_task
                      and replay.get("result", {}).get("task") == dgx_task
                      and _remote_task_rows(db) == task_rows, {"get": readback, "replay": replay})
            resumed.close()
            gateway.stop()
            gateway_config["peers"][1]["repositories"] = []
            _private_text(gateway_path, json.dumps(gateway_config))
            _start_gateway(ctx, gateway, gateway_path)
            ungranted = connection(leaves["second"])
            _, readback = _rpc(ungranted, "GetTask", {"id": dgx_task["id"]})
            _, listed = _rpc(ungranted, "ListTasks", {})
            _, replay = _rpc(ungranted, "SendMessage", _message(dgx_request))
            ctx.check("removing a repository grant hides old tasks and prevents replay disclosure",
                      readback.get("error", {}).get("code") == -32001
                      and listed.get("result", {}).get("totalSize") == 0
                      and listed.get("result", {}).get("tasks") == []
                      and "error" in replay and _remote_task_rows(db) == task_rows,
                      {"get": readback, "list": listed, "replay": replay})
            for client in clients:
                client.close()
            clients.clear()
            gateway.stop()
            _admit_only_lifecycle(ctx, root, Daemon, McpSession, make_fixture_repo, free_port, ca, leaves)
            _execute_mode_lifecycle(ctx, root, Daemon, McpSession, make_fixture_repo, free_port, ca, leaves)
        finally:
            for client in clients:
                client.close()
            if pin_server is not None:
                pin_server.shutdown()
                pin_server.server_close()
            if pin_thread is not None:
                pin_thread.join(timeout=5)
            gateway.stop()
        ctx.done()
