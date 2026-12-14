"""Fixed Docker Edge templates. Each operation opens a fresh SSH connection."""

from __future__ import annotations

import asyncio
import base64
import hashlib
import inspect
import json
import os
import re
import shlex
import stat
import sys

from tachi_edge_jobs import INLINE_JOBS as JOBS, MAX_BYTES, validate_input

WIRE_LIMIT = 90 * 1024  # base64 of 64 KiB plus JSON metadata


def _validate_manifest(manifest, schema, jobs, limit):
    fields = {
        "schema": re.escape(schema), "job_id": r"[0-9a-f]{32}",
        "node": r"[A-Za-z0-9][A-Za-z0-9_.-]{0,47}",
        "host": r"[A-Za-z0-9][A-Za-z0-9_.-]{0,127}",
        "job": "|".join(jobs), "image": r"sha256:[0-9a-f]{64}",
        "input_sha256": r"[0-9a-f]{64}", "head": r"[0-9a-f]{40}",
        "claim_id": r"claim-[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}",
    }
    if (not isinstance(manifest, dict)
            or manifest.keys() != fields.keys() | {"byte_size", "transition_version"}
            or any(not isinstance(manifest[k], str) or not re.fullmatch(pattern, manifest[k])
                   for k, pattern in fields.items())
            or type(manifest["byte_size"]) is not int or not 1 <= manifest["byte_size"] <= limit
            or type(manifest["transition_version"]) is not int or manifest["transition_version"] != 1):
        raise ValueError("invalid Edge manifest")


def _validate(manifest):
    _validate_manifest(manifest, "tachi.edge.v1", JOBS, MAX_BYTES)


def _verify_input(manifest, payload):
    validate_input(manifest["job"], payload)
    if (len(payload) != manifest["byte_size"]
            or hashlib.sha256(payload).hexdigest() != manifest["input_sha256"]):
        raise ValueError("Edge input does not match manifest or template")


def _receipt(manifest, output, code):
    job = manifest["job"]
    if (type(code) is not int or code not in ((0, 1) if job == "c-check" else (0,))
            or (job == "c-check" and output)
            or (job == "sha256" and output != manifest["input_sha256"].encode() + b"  -\n")
            or (job == "sort-lines" and len(output) != manifest["byte_size"])):
        raise RuntimeError("unexpected Docker result for " + job)
    return dict(manifest=manifest, output_b64=base64.b64encode(output).decode(),
                output_sha256=hashlib.sha256(output).hexdigest(), output_size=len(output),
                exit_code=code)


def _decode(manifest, data):
    receipt = json.loads(data)
    _validate(receipt["manifest"])
    output = base64.b64decode(receipt["output_b64"], validate=True)
    if (type(receipt["output_size"]) is not int
            or receipt != _receipt(manifest, output, receipt["exit_code"])):
        raise RuntimeError("mismatched Edge receipt")
    return receipt


async def _bounded(argv, data, limit, timeout, stderr=None, cleanup=None):
    process = await asyncio.create_subprocess_exec(
        *argv, stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
        stderr=stderr, limit=limit,
    )

    async def exchange():
        process.stdin.write(data)
        process.stdin.close()
        try:
            await process.stdout.readexactly(limit + 1)
        except asyncio.IncompleteReadError as end:
            return end.partial, await process.wait()
        raise RuntimeError("Edge response exceeded size limit")

    async def drain():
        while await process.stdout.read(4096):
            pass
        await process.wait()

    try:
        return await asyncio.wait_for(exchange(), timeout)
    finally:
        if process.returncode is None:
            process.kill()
            await asyncio.wait_for(drain(), 2)
            if cleanup:
                try:
                    remover = await asyncio.create_subprocess_exec(
                        "docker", "rm", "-f", cleanup,
                        stdin=asyncio.subprocess.DEVNULL,
                        stdout=asyncio.subprocess.DEVNULL,
                        stderr=asyncio.subprocess.DEVNULL,
                    )
                    await asyncio.wait_for(remover.wait(), 10)
                except Exception:
                    pass


def _run(manifest, payload):
    entrypoint, args, label = {
        "sha256": ("/usr/bin/sha256sum", [], "checksum"),
        "sort-lines": ("/usr/bin/sort", [], "sort-lines"),
        "c-check": (
            "/usr/bin/timeout",
            ["-k", "1", "20", "/usr/bin/gcc", "-std=c11", "-Wall", "-Werror",
             "-pedantic-errors", "-fsyntax-only", "-x", "c", "-"],
            "c-check",
        ),
    }[manifest["job"]]
    container = "tachi-edge-" + manifest["job_id"]
    argv = [
        "docker", "run", "--rm", "-i", "--name=" + container, "--pull=never", "--network=none",
        "--read-only", "--pids-limit=16", "--memory=64m", "--cpus=0.5",
        "--cap-drop=ALL", "--security-opt=no-new-privileges", "--user=65534:65534",
        "--env=LC_ALL=C", "--label=tachi.dogfood=edge-" + label,
        "--label=tachi.edge.job=" + manifest["job_id"], "--entrypoint=" + entrypoint,
        manifest["image"], *args,
    ]
    # Never return compiler diagnostics (which can include source text).
    output, code = asyncio.run(_bounded(
        argv, payload, MAX_BYTES, 30, asyncio.subprocess.DEVNULL, cleanup=container,
    ))
    return _receipt(manifest, output, code)


def _private(fd, kind):
    info = os.fstat(fd)
    if not kind(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
        raise RuntimeError("unexpected Edge scratch type, owner or mode")


def _remote():
    request = sys.stdin.buffer.read(WIRE_LIMIT + 1)
    if len(request) > WIRE_LIMIT:
        raise ValueError("oversized Edge request")
    action, manifest, payload_b64 = json.loads(request)
    _validate(manifest)
    path = "/tmp/tachi-edge-" + manifest["job_id"]
    os.umask(0o077)
    if action == "submit":
        payload = base64.b64decode(payload_b64, validate=True)
        _verify_input(manifest, payload)
        os.mkdir(path, 0o700)  # Exclusive reservation survives an interrupted run.
    elif action not in ("fetch", "ack") or payload_b64:
        raise ValueError("invalid Edge operation")

    try:
        directory = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    except FileNotFoundError:
        if action == "ack":
            print("ok")
            return
        raise
    try:
        _private(directory, stat.S_ISDIR)
        name = "receipt.json"
        if action == "submit":
            receipt = _run(manifest, payload)
            fd = os.open("pending", os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600, dir_fd=directory)
            with os.fdopen(fd, "w") as stream:
                json.dump(receipt, stream)
                stream.flush()
                os.fsync(fd)
            os.rename("pending", name, src_dir_fd=directory, dst_dir_fd=directory)
            os.fsync(directory)
        else:
            try:
                fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=directory)
            except FileNotFoundError:
                if action == "ack" and not os.listdir(directory):
                    os.rmdir(path)
                    print("ok")
                    return
                raise
            with os.fdopen(fd, "rb") as stream:
                _private(fd, stat.S_ISREG)
                data = stream.read(WIRE_LIMIT + 1)
            if len(data) > WIRE_LIMIT:
                raise RuntimeError("oversized Edge receipt")
            receipt = _decode(manifest, data)
            if action == "fetch":
                print(json.dumps(receipt))
                return
            os.unlink(name, dir_fd=directory)
            os.rmdir(path)
        print("ok")
    finally:
        os.close(directory)


# Share the exact validators across hosts. Only fixed function source crosses
# the login shell. The operation, manifest and payload travel exclusively on stdin.
_PROGRAM = (
    "import asyncio, base64, hashlib, json, os, re, stat, sys\n"
    f"JOBS = {JOBS!r}\nMAX_BYTES = {MAX_BYTES}\nWIRE_LIMIT = {WIRE_LIMIT}\n"
    + "\n".join(inspect.getsource(fn) for fn in (
        validate_input, _validate_manifest, _validate, _verify_input, _receipt, _decode, _bounded, _run, _private, _remote,
    ))
    + """
try:
    _remote()
except Exception as error:
    sys.exit("Edge operation failed: " + type(error).__name__)
"""
)


def _session(host, manifest, action, payload=b""):
    _validate(manifest)
    if host != manifest["host"]:
        raise ValueError("unexpected Edge SSH host")
    if action == "submit":
        _verify_input(manifest, payload)
    request = json.dumps([action, manifest, base64.b64encode(payload).decode()]).encode()
    argv = [
        "ssh", "-T", "-S", "none", "-oBatchMode=yes", "-oStrictHostKeyChecking=yes",
        "-oClearAllForwardings=yes", "-oForwardAgent=no", "-oForwardX11=no",
        "-oConnectTimeout=10", host, shlex.join(["python3", "-I", "-c", _PROGRAM]),
    ]
    try:
        output, code = asyncio.run(_bounded(argv, request, WIRE_LIMIT, 55 if action == "submit" else 20))
        if code:
            raise RuntimeError(f"SSH exited {code}")
        if action == "fetch":
            return _decode(manifest, output)
        if output != b"ok\n":
            raise RuntimeError("unconfirmed response")
    except Exception as error:
        raise RuntimeError(f"Edge {action} failed for {manifest['job_id']}") from error


def submit(host: str, manifest: dict, payload: bytes) -> None:
    _session(host, manifest, "submit", payload)


def fetch(host: str, manifest: dict) -> dict:
    return _session(host, manifest, "fetch")


def acknowledge(host: str, manifest: dict) -> None:
    _session(host, manifest, "ack")
