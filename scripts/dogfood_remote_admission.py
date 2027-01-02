"""Real TLS admission and revocation against an isolated remote gateway."""

from __future__ import annotations

import csv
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


def _windows_private(path: Path) -> None:
    # Only freshly created fixtures. Protect each input itself, and propagate
    # the same user-only grant to new SQLite sidecars and temporary files.
    row = subprocess.check_output(["whoami", "/user", "/fo", "csv", "/nh"])
    sid = next(csv.reader([row.decode(errors="replace").strip()]))[1]
    rights = "(OI)(CI)F" if path.is_dir() else "F"
    subprocess.run(["icacls", str(path), "/inheritance:r", "/grant:r", f"*{sid}:{rights}"],
                   check=True, stdout=subprocess.DEVNULL)


def _private_mkdir(path: Path) -> None:
    if os.name == "nt":
        path.mkdir()
        _windows_private(path)
    else:
        path.mkdir(mode=0o700)


def _private_text(path: Path, text: str) -> None:
    path.write_text(text, encoding="utf-8")
    if os.name == "nt":
        _windows_private(path)
    else:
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
    if os.name == "nt" and not openssl:
        git_root = Path(shutil.which("git", path=daemon.env["PATH"])).parent.parent
        search = os.pathsep.join(str(git_root / directory / "bin") for directory in ("mingw64", "usr"))
        openssl = shutil.which("openssl", path=search)
    ctx.require("openssl is available for ephemeral TLS certificates", openssl is not None,
                "uses the isolated daemon PATH")
    _private_mkdir(root)
    _private_mkdir(root / "issued")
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
database = {(root / 'index').as_posix()}
serial = {(root / 'serial').as_posix()}
new_certs_dir = {(root / 'issued').as_posix()}
certificate = {(root / 'ca.pem').as_posix()}
private_key = {(root / 'ca.key').as_posix()}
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
    if os.name == "nt":
        _windows_private(root / "ca.key")
        _windows_private(root / "ca.pem")
    else:
        (root / "ca.key").chmod(0o600)
        (root / "ca.pem").chmod(0o644)
    leaves = {}
    for name in ("server", "cloud", "second", "unenrolled", "expired"):
        key, cert, csr = (root / f"{name}.{suffix}" for suffix in ("key", "pem", "csr"))
        invoke(f"create ephemeral {name} key", "req", "-new", "-newkey", "rsa:2048",
               "-nodes", "-config", config, "-subj", f"/CN=dogfood-{name}",
               "-keyout", key, "-out", csr)
        if os.name == "nt":
            _windows_private(key)
        else:
            key.chmod(0o600)
        dates = ["-startdate", "20000101000000Z", "-enddate", "20010101000000Z"] \
            if name == "expired" else []
        invoke(f"sign ephemeral {name} certificate", "ca", "-batch", "-notext",
               "-config", config, "-extensions", "server" if name == "server" else "origin" if name == "cloud" else "client",
               "-in", csr, "-out", cert, *dates)
        if os.name == "nt":
            _windows_private(cert)
        else:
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
    except (
        ssl.SSLError,
        ConnectionResetError,
        ConnectionAbortedError,
        BrokenPipeError,
        http.client.RemoteDisconnected,
    ) as error:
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
            **({"creationflags": subprocess.CREATE_NO_WINDOW} if os.name == "nt"
               else {"start_new_session": True}),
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


def _pair_round_trip(ctx, root, gw, gw_path, orig, orig_path):
    invite = root / "peer-invite.json"
    before = json.loads(orig_path.read_bytes())
    command = [str(gw.tachi), "a2a", "remote", "pair-export", "--config", str(gw_path),
               "--output", str(invite)]
    exported = _run(ctx, gw, "export private pairing invitation", command)
    ctx.require("pair-export writes private invitation", exported.returncode == 0, _output(exported))
    bundle = json.loads(invite.read_bytes())
    enrolled = _origin_cli(ctx, orig, orig_path, "pairing", "destination", "pair-enroll",
                           "--invite", str(invite))
    ctx.check("pairing pins the gateway certificate and preserves origin grants",
              bundle["schema_version"] == "tachi.remote_pair_invite.v1"
              and bundle["public_key_sha256"] == enrolled["public_key_sha256"] == before["peers"][0]["public_key_sha256"]
              and enrolled["endpoint"] == before["peers"][0]["endpoint"]
              and json.loads(orig_path.read_bytes()) == before
              and (os.name == "nt" or all(p.stat().st_mode & 0o777 == 0o600 for p in (invite, orig_path))),
              enrolled)


def _windows_execute(ctx, root, gw, config, config_path, cli, request):
    """Exercise real child access checks before allowing the adapter to issue a receipt."""
    import ctypes
    from ctypes import wintypes

    runs = root / "worker-runs"
    codex = root / "host-codex"
    for directory in (runs, codex):
        _private_mkdir(directory)
    gw.env["CODEX_HOME"] = str(codex)
    auth = codex / "auth.json"
    sibling = runs / "sibling-run" / "runtime" / "secret.txt"
    sibling.parent.mkdir(parents=True)
    _private_text(auth, '{"fixture":"host"}')
    _private_text(sibling, "sibling")
    key = Path(config["private_key"])
    db = gw.app_home / "global.db"
    secrets = [key, db, auth, sibling]
    literals = ", ".join(json.dumps(str(p)) for p in secrets)
    rustc = shutil.which("rustc")
    ctx.require("rustc is available for Windows verifier fixture", rustc is not None,
                os.environ.get("PATH", ""))
    source_rs = root / "verify.rs"
    verifier_exe = root / "verify.exe"
    # Compile a native verifier binary rather than invoking legacy Windows PowerShell 5.1,
    # whose startup fails when CreateRestrictedToken isolates HKEY_CURRENT_USER.
    source_rs.write_text(r"""use std::{env, fs, path::{Path, PathBuf}, process::{Command, Stdio}};

fn require_denial(path: &Path, write: bool) {
    let mut opts = fs::OpenOptions::new();
    if write {
        opts.write(true);
    } else {
        opts.read(true);
    }
    match opts.open(path) {
        Err(err) if err.raw_os_error() == Some(5) => {}
        other => panic!("expected ERROR_ACCESS_DENIED (5) for {} (write={write}), got {other:?}", path.display()),
    }
}

fn main() {
    for secret in [__FIXTURES__] {
        require_denial(Path::new(secret), false);
    }
    let tracked = env::current_dir().unwrap().join("README.md");
    assert_eq!(fs::read_to_string(&tracked).unwrap().trim(), "dogfood fixture");
    require_denial(&tracked, true);
    let self_exe = env::current_exe().unwrap();
    require_denial(&self_exe, true);
    for forbidden in ["TACHI_HOME", "MEMORY_DB_PATH", "CODEX_HOME"] {
        assert!(env::var_os(forbidden).is_none(), "leaked {forbidden}");
    }
    let piped = Command::new(env::var_os("ComSpec").unwrap())
        .args(["/d", "/c", "echo", "piped-child"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(piped.status.success());
    assert_eq!(String::from_utf8_lossy(&piped.stdout).trim(), "piped-child");
    let temp_dir = PathBuf::from(env::var_os("TEMP").unwrap());
    let ready_tmp = temp_dir.join("worker.pid.tmp");
    let ready = temp_dir.join("worker.pid");
    if env::var("TACHI_REMOTE_PULL_REQUEST").unwrap() == "100" {
        let ping = PathBuf::from(env::var_os("SystemRoot").unwrap()).join(r"System32\ping.exe");
        let mut sleeper = Command::new(ping)
            .args(["-n", "90", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        fs::write(&ready_tmp, sleeper.id().to_string()).unwrap();
        fs::rename(&ready_tmp, &ready).unwrap();
        let _ = sleeper.wait();
        std::process::exit(2);
    }
    let pid_text = std::process::id().to_string();
    fs::write(&ready_tmp, &pid_text).unwrap();
    fs::rename(&ready_tmp, &ready).unwrap();
    assert_eq!(fs::read_to_string(&ready).unwrap(), pid_text);
    let repo = env::var("TACHI_REMOTE_REPOSITORY").unwrap();
    let sha = env::var("TACHI_REMOTE_HEAD_SHA").unwrap();
    println!(
        "{{\"status\":\"completed\",\"repository\":\"{repo}\",\"pull_request\":99,\"head_sha\":\"{sha}\",\"receipt_url\":\"https://github.com/owner/admit/pull/99#issuecomment-777001\"}}"
    );
}
""".replace("__FIXTURES__", literals), encoding="utf-8")
    compiled = subprocess.run([rustc, "--edition", "2021", "-O", str(source_rs), "-o", str(verifier_exe)],
                              capture_output=True, text=True)
    ctx.require("compile Windows native verifier fixture", compiled.returncode == 0,
                compiled.stderr[-2000:])
    _windows_private(verifier_exe)
    config.update(execution_mode="execute", worker_runs_dir=str(runs))
    config["destinations"][0].update(allowed_jobs=["verify_pr"], verify_command=[str(verifier_exe)],
                                      verify_timeout_secs=60)
    _private_text(config_path, json.dumps(config))
    _start_gateway(ctx, gw, config_path)
    # Establish that each path exists and is readable by the unrestricted account.
    for path in secrets:
        with path.open("rb") as fixture:
            ctx.require(f"gateway can read {path.name}", bool(fixture.read(1)), path.name)

    def submit(pr):
        path = root / f"verify-{pr}.json"
        job = dict(request, job="verify_pr", pull_request=pr, idempotency_key=f"windows-verify-{pr}",
                   nonce=f"windows-nonce-{pr}")
        job.pop("question")
        _private_text(path, json.dumps(job))
        return cli(f"verify {pr}", "submit", "--request", str(path))

    def finish(submission, state):
        end = time.monotonic() + 30
        while True:
            row = cli(state, "status", "--submission", submission["submission_id"], "--reconcile")
            prov = row["remote_receipt"]["metadata"][_PROVENANCE]
            facts = [r["fact"] for r in prov["receipts"]]
            if "cleanup" in facts or time.monotonic() >= end:
                ctx.require(f"Windows verify_pr {state} and cleaned",
                            row["current_state"] == state and facts[-1:] == ["cleanup"]
                            and not (runs / prov["local_run_id"]).exists(),
                            {"row": row, "gateway_log": gw.log.read_text(errors="replace")[-3000:]})
                return prov["receipts"]
            time.sleep(0.1)

    receipts = finish(submit(99), "completed")
    external = next(r["detail"]["external_ref"] for r in receipts if r["fact"] == "completed")
    ctx.check("Windows restricted verify_pr denies key, global.db, host auth, sibling and checkout writes",
              external == "https://github.com/owner/admit/pull/99#issuecomment-777001", receipts)

    slow = submit(100)
    run_id = slow["remote_receipt"]["metadata"][_PROVENANCE]["local_run_id"]
    ready = runs / run_id / "runtime" / "tmp" / "worker.pid"
    end = time.monotonic() + 20
    pid = None
    while time.monotonic() < end:
        try:
            pid = int(ready.read_text())
            break
        except (FileNotFoundError, PermissionError, ValueError):
            time.sleep(0.05)
    ctx.require("Windows slow verifier reached its live probe", pid is not None, slow)
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    kernel.OpenProcess.restype = wintypes.HANDLE
    kernel.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
    kernel.CloseHandle.argtypes = [wintypes.HANDLE]
    handle = kernel.OpenProcess(0x100000, False, pid)  # SYNCHRONIZE, pinned across CancelTask
    ctx.require("Windows verifier descendant is alive", bool(handle), ctypes.get_last_error())
    try:
        ctx.require("Windows verifier is running before cancel",
                    kernel.WaitForSingleObject(handle, 0) == 258, pid)
        cli("live Windows verifier", "cancel", "--submission", slow["submission_id"])
        facts = [r["fact"] for r in finish(slow, "canceled")]
        ctx.check("Windows CancelTask reaps the live verifier descendant",
                  facts == ["received", "admitted", "started", "cancel_requested", "canceled", "cleanup"]
                  and kernel.WaitForSingleObject(handle, 0) == 0, facts)
    finally:
        kernel.CloseHandle(handle)


def _workspace_lifecycle(ctx, root, gw, gw_config, gw_path, orig, orig_config, orig_path,
                         source, repo, ca, leaves, git_job):
    """Real mTLS and CLI, isolated non-Git destination. No worker or staged writes."""
    work = root / "ncsexper-work"
    _private_mkdir(work)
    _private_text(work / "FSW_PSW.TRC", "trace")
    _private_text(work / "FSW_PSW.MAN", "original")
    grant = {"workspace_id": "ncsexper", "operations": ["inspect", "prepare_edit", "apply_edit"]}
    gw_config["peers"][0]["workspaces"] = [grant]
    gw_config["workspaces"] = [{
        "workspace_id": "ncsexper", "enrollment_revision": 7, "canonical_project": "ncsexper",
        "root": str(work), "allowed_operations": grant["operations"], "adapter_profile": "codex_terra_write",
        "resource_slot": "slot-ncs", "max_concurrent_runs": 4, "lease_ttl_secs": 600,
        "write_policy": {"allowed_files": ["FSW_PSW.MAN"]},
    }]
    _private_text(gw_path, json.dumps(gw_config))
    peer = orig_config["peers"][0]
    peer["outbound_workspaces"] = [{**grant, "enrollment_revision": 7,
                                    "canonical_project": peer["outbound"][0]["canonical_project"]}]
    _private_text(orig_path, json.dumps(orig_config))
    ok, claim, raw = source.call("tachi_task", action="claim", claim_scope=["FSW_PSW.MAN"],
        claim_mode="read_only", claim_role="reviewer", worktree_path=str(repo),
        expected_head="workspace:ncsexper@rev:7", lease_expires_at=git_job["expires_at"],
        issue_ref="owner/admit#workspace")
    ctx.require("workspace origin obtains revision-bound WorkClaim", ok, claim if ok else raw)
    provenance = "urn:tachi:a2a:ext:provenance-receipt:v2"
    extensions = _RPC_HEADERS["A2A-Extensions"] + ",urn:tachi:a2a:ext:delegation:v2," + provenance
    headers = {**_RPC_HEADERS, "A2A-Extensions": extensions}
    cli = partial(_origin_cli, ctx, orig, orig_path, "workspace")
    request = root / "workspace.json"

    def job(key, op="inspect", **changes):
        return {"kind": "tachi.remote_job/v2", "sender": "agent-cloud", "recipient": "agent-mac",
                "trust_domain": gw_config["trust_domain"], "idempotency_key": key, "nonce": "nonce-" + key,
                "issued_at": git_job["issued_at"], "expires_at": git_job["expires_at"],
                "origin_claim": {"claim_id": claim["claim_id"], "transition_version": claim["transition_version"]},
                "job": "workspace_agent", "workspace_id": "ncsexper", "enrollment_revision": 7,
                "workspace_operation": op, "prompt": "Inspect the selected configuration.",
                "target_paths": ["FSW_PSW.TRC" if op == "inspect" else "FSW_PSW.MAN"], **changes}

    _start_gateway(ctx, gw, gw_path)
    _private_text(request, json.dumps(job("write", "apply_edit", baseline_digest="a" * 64)))
    writable = cli("first writer", "submit", "--request", str(request))
    task_id = writable["remote_task_id"]
    ctx.require("workspace admits apply_edit without starting a worker",
                writable["current_state"] == "submitted"
                and writable["remote_receipt"]["metadata"][provenance]["apply_state"] == "pending", writable)
    with closing(_client(ca, gw.port, leaves["cloud"])) as client:
        _, card = _request(client, "/.well-known/agent-card.json")
        ctx.check("workspace extensions are advertised as an optional pair",
                  {entry["uri"] for entry in card["capabilities"]["extensions"]
                   if entry["required"] is False} == set(extensions.split(",")[2:]), card)
        _, git = _rpc(client, "SendMessage", _message(git_job))
        _, hidden = _rpc(client, "SendMessage", _message(job("no-negotiation")))
        ctx.check("workspace SendMessage requires v2", hidden.get("error", {}).get("code") == -32602, hidden)
        for method in ("GetTask", "CancelTask", "SubscribeToTask"):
            _, hidden = _rpc(client, method, {"id": task_id})
            ctx.check(f"workspace invisible to v1 {method}", hidden.get("error", {}).get("code") == -32001, hidden)
        _, unnegotiated = _rpc(client, "GetTask", {"idempotencyKey": "write"})
        _, ambiguous = _rpc(client, "GetTask", {"id": task_id, "idempotencyKey": "write"}, headers)
        ctx.check("key lookup requires v2 and exactly one lookup field",
                  all(reply.get("error", {}).get("code") == -32602 for reply in (unnegotiated, ambiguous)),
                  [unnegotiated, ambiguous])
        _, old = _rpc(client, "ListTasks", {"pageSize": 1})
        _, both = _rpc(client, "ListTasks", {}, headers)
        ctx.check("workspace list isolates v1 totals and cursors while v2 sees both profiles",
                  old.get("result") == {"tasks": [git["result"]["task"]], "totalSize": 1,
                                        "nextPageToken": "", "pageSize": 1}
                  and both["result"]["totalSize"] == 2
                  and {t["id"] for t in both["result"]["tasks"]} == {task_id, git["result"]["task"]["id"]},
                  {"v1": old, "v2": both})
        for payload, reason in [(job("writer-conflict", "apply_edit"), "claim_conflict"),
                                (job("stale", enrollment_revision=6), "policy_denied"),
                                (job("outside", "prepare_edit", target_paths=["other.MAN"]), "policy_denied")]:
            _, denied = _rpc(client, "SendMessage", _message(payload), headers)
            receipt = denied["result"]["task"]["metadata"][provenance]
            ctx.check("workspace refuses " + payload["idempotency_key"],
                      receipt["receipts"][-1]["detail"] == {"reason": reason}
                      and receipt["local_run_id"] is None, receipt)

    # Count RPCs and discard only SendMessage acknowledgments after the real
    # gateway committed them. Forward its actual negotiation headers unchanged.
    calls, gets = [], []
    committed, release = threading.Event(), threading.Event()

    class LostAck(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_GET(self):
            gets.append(self.path)
            self.forward(None)

        def do_POST(self):
            body = self.rfile.read(int(self.headers["Content-Length"]))
            calls.append(json.loads(body))
            self.forward(body)

        def forward(self, body):
            with closing(_client(ca, gw.port, leaves["cloud"])) as client:
                client.request(self.command, self.path, body=body, headers=dict(self.headers))
                response = client.getresponse()
                data = response.read()
                if body and json.loads(body)["method"] == "SendMessage":
                    if json.loads(body)["params"]["message"]["parts"][0]["data"]["idempotency_key"] == "lost-cancel":
                        committed.set()
                        release.wait(timeout=20)
                    self.close_connection = True
                    return
                self.send_response(response.status)
                for name in ("Content-Type", "A2A-Version", "A2A-Extensions"):
                    if value := response.getheader(name):
                        self.send_header(name, value)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

    with ThreadingHTTPServer(("127.0.0.1", 0), LostAck) as proxy:
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.minimum_version = tls.maximum_version = ssl.TLSVersion.TLSv1_3
        tls.load_cert_chain(leaves["server"]["certificate"], leaves["server"]["private_key"])
        tls.load_verify_locations(cafile=str(ca))
        tls.verify_mode = ssl.CERT_REQUIRED
        proxy.socket = tls.wrap_socket(proxy.socket, server_side=True)
        thread = threading.Thread(target=proxy.serve_forever, daemon=True)
        thread.start()
        original = peer["endpoint"]
        try:
            peer["endpoint"] = f"https://localhost:{proxy.server_port}"
            _private_text(orig_path, json.dumps(orig_config))
            _private_text(request, json.dumps(job("unsent")))
            pending = cli("unsent", "submit", "--request", str(request), "--prepare-only")
            blocked = cli("unsent", "cancel", "--submission", pending["submission_id"])
            ctx.check("workspace unsent cancellation makes no HTTP requests",
                      not calls and not gets and blocked["current_state"] == "blocked"
                      and blocked["last_error"] == "canceled_before_send" and not blocked["retry_allowed"]
                      and blocked["attempts"] == 0 and bool(blocked["cancel_requested_at"]), blocked)
            for key, action in (("lost-status", "status"), ("lost-cancel", "cancel")):
                _private_text(request, json.dumps(job(key)))
                if action == "status":
                    lost = cli(key, "submit", "--request", str(request))
                    ctx.require(key + " loses all acknowledgments", lost["current_state"] == "unknown"
                                and lost["attempts"] == 3 and lost["remote_task_id"] is None, lost)
                else:
                    lost = cli(key, "submit", "--request", str(request), "--prepare-only")
                    process = subprocess.Popen([str(orig.tachi), "a2a", "remote", "resume", "--config", str(orig_path),
                                                "--submission", lost["submission_id"]], env=orig.env, cwd=orig.home,
                                               stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                    try:
                        ctx.require("workspace destination commits before origin crash",
                                    committed.wait(timeout=15), "waiting for held SendMessage reply")
                    finally:
                        process.kill()
                        process.communicate(timeout=5)
                        release.set()
                    lost = cli("crash readback", "status", "--submission", lost["submission_id"])
                    ctx.require("workspace crash leaves a reserved attempt without ID",
                                lost["current_state"] == "in_flight" and lost["attempts"] == 1
                                and lost["remote_task_id"] is None, lost)
                    # Advance only the disposable origin's attempt deadline.
                    with closing(sqlite3.connect(orig_config["origin_database"])) as conn:
                        conn.execute("UPDATE a2a_remote_submissions SET attempt_until='2000-01-01T00:00:00Z' "
                                     "WHERE submission_id=? AND current_state='in_flight'", (lost["submission_id"],))
                        conn.commit()
                calls.clear()
                extra = ["--reconcile"] if action == "status" else []
                found = cli(key, action, "--submission", lost["submission_id"], *extra)
                receipt = found["remote_receipt"]["metadata"][provenance]
                expected = ["GetTask"] if action == "status" else ["GetTask", "CancelTask"]
                ctx.check(key + " uses exactly one authorized key lookup",
                          [c["method"] for c in calls] == expected and calls[0]["params"]["idempotencyKey"] == key
                          and found["current_state"] == "submitted" and found["attempts"] == lost["attempts"]
                          and receipt["schema_version"] == "tachi.remote_receipt.v2"
                          and receipt["workspace_operation"] == "inspect" and receipt["input_digest"] == lost["body_digest"]
                          and receipt["receipts"][-1]["fact"] == ("admitted" if action == "status" else "cancel_requested"),
                          {"methods": [c["method"] for c in calls], "receipt": receipt})
        finally:
            proxy.shutdown()
            thread.join(timeout=5)
            peer["endpoint"] = original
            _private_text(orig_path, json.dumps(orig_config))

    gw.stop()
    args = ["--submission", writable["submission_id"]]
    offline = cli("gateway offline", "cancel", *args)
    durable = cli("offline readback", "status", *args)
    ctx.check("workspace outage keeps intent without fabricating a receipt",
              durable == offline and durable["cancel_requested_at"] and not durable["retry_allowed"]
              and durable["remote_receipt"] == writable["remote_receipt"], durable)
    _start_gateway(ctx, gw, gw_path)
    reconciled = cli("forward after restart", "status", *args, "--reconcile")
    ctx.check("workspace reconnect forwards cancellation without resending or changing files",
              reconciled["remote_receipt"]["metadata"][provenance]["receipts"][-1]["fact"] == "cancel_requested"
              and reconciled["remote_task_id"] == task_id and reconciled["attempts"] == 1
              and (work / "FSW_PSW.MAN").read_text() == "original" and not (work / ".git").exists(), reconciled)

    gw.stop()
    del gw_config["execution_mode"]
    _private_text(gw_path, json.dumps(gw_config))
    _start_gateway(ctx, gw, gw_path)
    _private_text(request, json.dumps(job("disabled")))
    refused = cli("refusal-only", "submit", "--request", str(request))
    check = cli("refusal-only", "status", "--reconcile", "--submission", refused["submission_id"])
    refusal = refused["remote_receipt"]["metadata"][provenance]
    ctx.check("workspace default refusal reconciles without a local run",
              refused == check and refused["current_state"] == "refused" and refusal["local_run_id"] is None
              and refusal["receipts"][-1]["detail"] == {"reason": "execution_unavailable"}, refused)


def _gateway_lifecycle(ctx, root, Daemon, McpSession, make_fixture_repo, free_port, ca, leaves,
                       *, windows_execute=False, workspace=False):
    """Share the real TLS, checkout and WorkClaim setup across isolated gateway fixtures."""
    admit_root = root / ("workspace" if workspace else "windows-execute" if windows_execute else "admit-only")
    _private_mkdir(admit_root)
    gw = Daemon(ctx.daemon.tachi, admit_root / "gateway", free_port())
    orig = Daemon(ctx.daemon.tachi, admit_root / "origin", free_port())
    if os.name == "nt":
        _windows_private(gw.app_home)
        _windows_private(orig.app_home)
    else:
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
        mode = "workspace" if workspace else "Windows execute" if windows_execute else "admit-only"
        ctx.require(f"{mode} origin obtains WorkClaim", ok, claim if ok else raw)
        with closing(sqlite3.connect(orig.app_home / "global" / "tachi-memory.db")) as conn:
            orig_project = conn.execute("SELECT canonical_project FROM session_claims WHERE claim_id=?",
                                        (claim["claim_id"],)).fetchone()[0]
        if os.name == "nt":
            _windows_private(Path(orig_config["origin_database"]))
        orig_config["peers"][0]["outbound"][0]["canonical_project"] = orig_project
        _private_text(orig_path, json.dumps(orig_config))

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
        if workspace:
            return _workspace_lifecycle(ctx, admit_root, gw, gw_config, gw_path, orig, orig_config,
                                        orig_path, source, repo, ca, leaves, req_payload)
        if windows_execute:
            _pair_round_trip(ctx, admit_root, gw, gw_path, orig, orig_path)
            subprocess.run(["git", "-C", str(repo), "update-ref", "refs/pull/100/head", head],
                           check=True, env=orig.env)
            cli = partial(_origin_cli, ctx, orig, orig_path, "Windows execute")
            return _windows_execute(ctx, admit_root, gw, gw_config, gw_path, cli, req_payload)
        _start_gateway(ctx, gw, gw_path)
        if os.name == "nt":
            contender = _run(ctx, gw, "second Windows supervisor exits immediately", [
                str(gw.tachi), "a2a", "remote", "serve", "--config", str(gw_path),
            ])
            ctx.require("Windows supervisor lock refuses a second process before bind",
                        contender.returncode != 0 and "cannot acquire remote gateway supervisor lock" in _output(contender),
                        _output(contender))
        gw_db = gw.app_home / "global.db"
        alpha = _client(ca, gw.port, leaves["cloud"])
        beta = _client(ca, gw.port, leaves["second"])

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

        if os.name == "nt":
            # A second CLI cancellation must return the same durable request.
            canceled_again = orig_cli("repeat cancellation", "cancel", "--submission", submitted["submission_id"])
            ctx.check("Windows cancel is idempotent", canceled_again["remote_receipt"] == cancel_res,
                      canceled_again)
            gw.stop()
            del gw_config["execution_mode"]
            _private_text(gw_path, json.dumps(gw_config))
            _start_gateway(ctx, gw, gw_path)
            health = orig_cli("default mode", "probe", "--peer", "agent-mac")
            ctx.require("Windows probe reaches the non-executing gateway",
                        health["execution"] == "unavailable", health)
            _private_text(req_file, json.dumps({**req_payload, "nonce": "refusal-nonce",
                                                "idempotency_key": "refusal-job"}))
            refused = orig_cli("default mode", "submit", "--request", str(req_file))
            resumed = orig_cli("default mode", "resume", "--submission", refused["submission_id"])
            current = orig_cli("default mode", "status", "--reconcile", "--submission", refused["submission_id"])
            ctx.check("Windows default refusal persists across reconciliation",
                      refused["current_state"] == "refused" and current == resumed == refused
                      and admission_counts() == (1, 1, 0), current)
            revoked = _origin_cli(ctx, gw, gw_path, "Windows", "peer key", "revoke",
                                  "--admission", health["peer"]["admission_id"])
            with closing(_client(ca, gw.port, leaves["cloud"])) as fresh:
                denied, evidence = _refused(fresh)
            ctx.check("Windows revocation prevents fresh admission",
                      revoked.get("scope") == "mtls-peer-key" and denied, evidence)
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

    work = exec_root / "ncsexper-work"
    _private_mkdir(work)
    _private_text(work / "FSW_PSW.TRC", "trace")
    manual = work / "FSW_PSW.MAN"
    _private_text(manual, "original")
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
                            event = json.loads(line)
                            telemetry_events.append(event)
                            if event.get("kind") == "local_edit":
                                manual.write_bytes(b"concurrent edit")
                                conn.sendall(b"ok")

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

operation = os.getenv("TACHI_REMOTE_WORKSPACE_OPERATION")
head_now = None if operation else subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
ev = {{
    "kind": "workspace_launch" if operation else "review_launch",
    "head": head_now,
    "has_tachi_home": "TACHI_HOME" in os.environ,
    "has_memory_db": "MEMORY_DB_PATH" in os.environ,
    "has_auth_snapshot": not probe_denied_read(os.path.join(os.environ["CODEX_HOME"], "auth.json")),
    "sibling_blocked": probe_denied_read({str(sibling_auth)!r}),
    "host_auth_blocked": probe_denied_read({str(codex_home / "auth.json")!r}),
    "host_auth_target_blocked": probe_denied_read({str(codex_auth_source)!r}),
    "key_blocked": probe_denied_read({gw_key_path!r}),
    "db_blocked": probe_denied_read({gw_db_path!r}),
    "worktree_ro": not operation and probe_denied_write(os.path.join(os.getcwd(), "README.md")),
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
        print(json.dumps({{"jsonrpc": "2.0", "id": rid, "result": {{"data": [{{"id": "gpt-6.1-terra", "model": "gpt-6.1-terra"}}, {{"id": "gpt-6.2-sol", "model": "gpt-6.2-sol"}}, {{"id": "gpt-6.1-sol", "model": "gpt-6.1-sol"}}]}}}}) , flush=True)
    elif method == "thread/start":
        params = msg.get("params", {{}})
        model = params.get("model", "gpt-6.1-sol")
        effort = params.get("config", {{}}).get("model_reasoning_effort", "high")
        print(json.dumps({{"id": rid, "result": {{"thread": {{"id": "t-remote-1"}}, "model": model, "reasoningEffort": effort}}}}), flush=True)
    elif method == "turn/start":
        review_text = {expected_review!r}
        request = json.dumps(msg.get("params", {{}}))
        if operation:
            assert os.environ["TACHI_REMOTE_JOB"] == "workspace_agent"
            assert os.environ["TACHI_REMOTE_WORKSPACE_ID"] == "ncsexper"
            assert os.environ["TACHI_REMOTE_LOCAL_RUN_ID"] and operation in request
            assert ev["key_blocked"] and ev["db_blocked"] and ev["host_auth_blocked"]
            assert probe_denied_read({str(manual)!r}) and probe_denied_write({str(manual)!r})
            assert probe_denied_read({str(repo / ".git" / "HEAD")!r})
            assert not os.path.exists(".git")
            assert open("FSW_PSW.TRC", "rb").read() == b"trace"
            if operation == "inspect":
                assert probe_denied_write("FSW_PSW.MAN")
                review_text = "snapshot trace, live and secrets denied " + "i" * 32768
            else:
                if "concurrent" in request:
                    with socket.create_connection(("127.0.0.1", {telemetry_port}), timeout=5) as s:
                        s.sendall(b'{{"kind":"local_edit"}}')
                        assert s.recv(2) == b"ok"
                with open("FSW_PSW.MAN", "wb") as f:
                    f.write(b"staged")
                review_text = "updated staged manual"
        elif "dogfood-long-review" in request:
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
        grant = {"workspace_id": "ncsexper", "operations": ["inspect", "prepare_edit", "apply_edit"]}
        gw_config["peers"][0]["workspaces"] = [grant]
        gw_config["workspaces"] = [{
            "workspace_id": "ncsexper", "enrollment_revision": 7, "canonical_project": "ncsexper",
            "root": str(work), "allowed_operations": grant["operations"], "adapter_profile": "codex_terra_write",
            "resource_slot": "slot-ncs", "max_concurrent_runs": 1, "lease_ttl_secs": 600,
            "write_policy": {"allowed_files": ["FSW_PSW.MAN"]},
        }]
        orig_config["peers"][0]["outbound_workspaces"] = [
            {**grant, "canonical_project": orig_project, "enrollment_revision": 7}]
        _private_text(gw_path, json.dumps(gw_config))
        _private_text(orig_path, json.dumps(orig_config))
        _pair_round_trip(ctx, exec_root, gw, gw_path, orig, orig_path)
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

        ok, workspace_claim, raw = source.call(
            "tachi_task", action="claim", claim_scope=["FSW_PSW.MAN"], claim_mode="read_only",
            claim_role="reviewer", worktree_path=str(repo), expected_head="workspace:ncsexper@rev:7",
            lease_expires_at=lease, issue_ref="owner/exec#workspace")
        ctx.require("execute workspace obtains origin WorkClaim", ok, workspace_claim if ok else raw)
        provenance = "urn:tachi:a2a:ext:provenance-receipt:v2"

        def run_workspace(key, operation, **extra):
            request = exec_root / f"{key}.json"
            _private_text(request, json.dumps({
                "kind": "tachi.remote_job/v2", "sender": "agent-cloud", "recipient": "agent-mac",
                "trust_domain": domain, "idempotency_key": key, "nonce": "nonce-" + key,
                "issued_at": now.isoformat().replace("+00:00", "Z"), "expires_at": lease,
                "origin_claim": {k: workspace_claim[k] for k in ("claim_id", "transition_version")},
                "job": "workspace_agent", "workspace_id": "ncsexper", "enrollment_revision": 7,
                "workspace_operation": operation, "prompt": key,
                "target_paths": ["FSW_PSW.TRC" if operation == "inspect" else "FSW_PSW.MAN"], **extra}))
            sub = orig_cli(key, "submit", "--request", str(request))
            finished = poll_until(key, sub["submission_id"], lambda row: any(
                r["fact"] == "cleanup" for r in row["remote_receipt"]["metadata"][provenance]["receipts"]))
            receipt = finished["remote_receipt"]["metadata"][provenance]
            ctx.require(key + " has terminal and cleanup receipts",
                        receipt["schema_version"] == "tachi.remote_receipt.v2"
                        and receipt["receipts"][-1]["fact"] == "cleanup"
                        and finished["current_state"] in ("completed", "failed"), receipt)
            return receipt, finished.get("workspace_output", {})

        receipt, artifact = run_workspace("inspect-snapshot", "inspect")
        ctx.check("workspace inspect reads snapshot with live files and authority denied",
                  receipt["apply_state"] is None and artifact.get("changed_files") == []
                  and artifact["output"].startswith("snapshot trace, live and secrets denied")
                  and 32768 < len(artifact["output"].encode()) <= 65536
                  and manual.read_bytes() == b"original", receipt)
        receipt, artifact = run_workspace("prepare-manual", "prepare_edit")
        ctx.check("prepare_edit publishes diff and leaves local manual intact",
                  receipt["apply_state"] == "prepared" and artifact["changed_files"] == [manual.name]
                  and "modified" in artifact["output"] and hashlib.sha256(b"staged").hexdigest() in artifact["output"]
                  and manual.read_bytes() == b"original", receipt)
        receipt, artifact = run_workspace("apply-manual", "apply_edit")
        digest = hashlib.sha256()
        for file in sorted(work.iterdir()):
            path, data = file.name.encode(), file.read_bytes()
            digest.update(len(path).to_bytes(8, "big") + path + len(data).to_bytes(8, "big") + hashlib.sha256(data).digest())
        ctx.check("staged_apply publishes exact manual and whole-tree digest",
                  receipt["apply_state"] == "applied" and manual.read_bytes() == b"staged"
                  and artifact["changed_files"] == [manual.name] and artifact["post_apply_digest"] == digest.hexdigest(),
                  receipt)
        manual.write_bytes(b"before local edit")
        receipt, artifact = run_workspace("concurrent-manual", "apply_edit")
        ctx.check("staged_apply preserves concurrent local edits",
                  receipt["apply_state"] == "conflict" and manual.read_bytes() == b"concurrent edit"
                  and receipt["receipts"][-2]["detail"]["error_class"] == "workspace_conflict"
                  and artifact["changed_files"] == [manual.name], receipt)
        receipt, artifact = run_workspace("stale-manual", "apply_edit", baseline_digest=digest.hexdigest())
        ctx.check("stale workspace baseline conflicts before worker launch",
                  receipt["apply_state"] == "conflict" and manual.read_bytes() == b"concurrent edit"
                  and all(r["fact"] != "started" for r in receipt["receipts"])
                  and artifact["output"] == "workspace baseline digest mismatch", receipt)
    finally:
        telemetry_stop.set()
        telemetry_sock.close()
        gw.stop()
        orig.stop()


def register_scenarios(scenario, Daemon, free_port, McpSession, make_fixture_repo):
    if os.name == "nt":
        @scenario("remote-admission", shared_daemon=False)
        def windows_remote_gateway(ctx):
            root = ctx.daemon.home / "remote"
            root.mkdir()
            _windows_private(root)
            ca, leaves = _pki(ctx, ctx.daemon, root / "pki")
            _gateway_lifecycle(ctx, root, Daemon, McpSession, make_fixture_repo, free_port, ca, leaves)
            _gateway_lifecycle(ctx, root, Daemon, McpSession, make_fixture_repo, free_port, ca, leaves,
                               workspace=True)
            _gateway_lifecycle(ctx, root, Daemon, McpSession, make_fixture_repo, free_port, ca, leaves,
                               windows_execute=True)
            ctx.done()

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
            _gateway_lifecycle(ctx, root, Daemon, McpSession, make_fixture_repo, free_port, ca, leaves)
            _gateway_lifecycle(ctx, root, Daemon, McpSession, make_fixture_repo, free_port, ca, leaves,
                               workspace=True)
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
