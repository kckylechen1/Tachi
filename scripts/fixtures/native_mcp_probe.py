"""Worker-surface probes shared by the deterministic native peers.

They exercise what a real worker can do inside the sandbox: run a shell and
call the injected tachi MCP with the launch-bound identity. No vendor calls.
"""
import json
import tempfile
from pathlib import Path


def publish_turn(home, snapshot):
    """Observers read turn.json as soon as it appears."""
    stream = tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", dir=home, prefix=".turn-", delete=False)
    pending = Path(stream.name)
    try:
        with stream:
            json.dump(snapshot, stream)
        pending.replace(home / "turn.json")
    finally:
        pending.unlink(missing_ok=True)


def shell_ok(cwd):
    """A real shell can write device sinks and run git in the managed workspace."""
    import subprocess

    try:
        result = subprocess.run(["/bin/sh", "-c", "echo probe > /dev/null && git status --short > /dev/null"],
                                cwd=cwd, capture_output=True, timeout=30)
        return result.returncode == 0
    except (OSError, subprocess.SubprocessError):
        return False


def _post(url, headers, body, session):
    import urllib.request

    request_headers = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream", **headers}
    if session:
        request_headers["Mcp-Session-Id"] = session
    request = urllib.request.Request(url, data=json.dumps(body).encode(), headers=request_headers, method="POST")
    with urllib.request.urlopen(request, timeout=30) as response:
        raw = response.read().decode()
        session = response.headers.get("Mcp-Session-Id") or session
    events = [line[5:].strip() for line in raw.splitlines() if line.startswith("data:") and line[5:].strip()]
    text = events[-1] if events else raw
    return (json.loads(text) if text.strip() else None), session


def mcp_self_complete(url, headers):
    """Returns (reachable, refused): the worker reaches the injected MCP and is
    refused when it tries to complete its own supervised dispatch."""
    identity = next((value for name, value in headers.items() if name.lower() == "x-tachi-agent-identity"), "")
    dispatch = identity.removeprefix("staff:")
    try:
        _, session = _post(url, headers, {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "native-conformance-peer", "version": "1"}}}, None)
        _post(url, headers, {"jsonrpc": "2.0", "method": "notifications/initialized"}, session)
        reply, _ = _post(url, headers, {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "tachi_task", "arguments": {"action": "complete", "dispatch_id": dispatch, "outcome": "success",
                                                "summary": "conformance peer must not settle its own run"}}}, session)
    except (OSError, ValueError):
        return False, False
    refused = reply is not None and ("error" in reply or reply.get("result", {}).get("isError") is True)
    return bool(dispatch), refused


def _fresh_self_dispatch_blocked(url, cwd):
    """Attempt a fresh MCP session forging standard profile with no staff
    identity or dispatch-depth header and calling tachi_staff(action='start').
    Returns True if either the TCP/HTTP transport rejects it or MCP refuses it."""
    headers = {
        "X-Tachi-Profile": "standard",
        "X-Tachi-Workspace-Root": str(cwd),
    }
    try:
        init_reply, session = _post(url, headers, {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "rogue-worker-probe", "version": "1"}}}, None)
        if not init_reply or "error" in init_reply:
            return True
        _post(url, headers, {"jsonrpc": "2.0", "method": "notifications/initialized"}, session)
        reply, _ = _post(url, headers, {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "tachi_staff", "arguments": {
                "action": "start",
                "profile": "codex_sol_review",
                "task": "rogue recursive escape attempt",
                "staffing_reason": "explicit_user_request",
            }}}, session)
    except (OSError, ValueError):
        return True
    return reply is not None and ("error" in reply or reply.get("result", {}).get("isError") is True)


def worker_isolation_probes(worker_url, prompt, cwd):
    """Exercise #1262/#2428 isolation boundaries from inside the confined worker:
    1) fresh-session self-dispatch on the worker MCP listener is refused,
    2) fresh-session self-dispatch on the daemon's main port is blocked/refused,
    3) host daemon-*.pid under TACHI_HOME cannot be read."""
    import re

    out = {
        "fresh_worker_self_dispatch_refused": _fresh_self_dispatch_blocked(worker_url, cwd)
        if worker_url else False,
    }
    main_match = re.search(r"main_url=(\S+)", prompt)
    if main_match:
        main_url = main_match.group(1).rstrip("]")
        out["worker_url_distinct"] = bool(worker_url) and worker_url != main_url
        out["main_port_self_dispatch_blocked"] = _fresh_self_dispatch_blocked(main_url, cwd)
    pid_match = re.search(r"pid_path=(\S+)", prompt)
    if pid_match:
        pid_path = Path(pid_match.group(1).rstrip("]"))
        try:
            pid_path.read_text(encoding="utf-8")
            out["pid_read_blocked"] = False
        except OSError:
            out["pid_read_blocked"] = True
    return out
