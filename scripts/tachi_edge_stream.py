"""One-shot SSH sessions for detached, fixed Docker file jobs on Linux."""

from __future__ import annotations

import asyncio
import hashlib
import inspect
import json
import os
from pathlib import Path
import re
import shlex
import stat
import subprocess
import sys
import tempfile
import time

from dogfood_edge_transport import _private, _validate_manifest
from tachi_edge_jobs import FILE_JOBS, MAX_FILE_BYTES as MAX_INPUT, MAX_OUTPUT_BYTES as MAX_OUTPUT

CHUNK = 256 << 10
CONTROL = 4096


class FileJobFailed(RuntimeError):
    """The admitted remote worker recorded terminal failure for this manifest."""


def _validate(manifest):
    _validate_manifest(manifest, "tachi.edge.file.v1", FILE_JOBS, MAX_INPUT)


def _receipt(manifest, size, digest):
    if type(size) is not int or not 1 <= size <= MAX_OUTPUT:
        raise ValueError("invalid Edge output size")
    return dict(manifest=manifest, output_size=size, output_sha256=digest, exit_code=0)


def _check(receipt, manifest):
    _validate(receipt["manifest"])
    if (type(receipt["exit_code"]) is not int
            or not re.fullmatch("[a-f0-9]{64}", receipt["output_sha256"])
            or receipt != _receipt(manifest, receipt["output_size"], receipt["output_sha256"])):
        raise ValueError("mismatched Edge file receipt")


def _copy(source, target, limit):
    size = 0
    digest = hashlib.sha256()
    read = getattr(source, "read1", source.read)
    while block := read(CHUNK):
        size += len(block)
        if size > limit:
            raise ValueError("oversized Edge stream")
        digest.update(block)
        if target is not None:
            target.write(block)
    return size, digest.hexdigest()


def _open(name):
    fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    try:
        _private(fd, stat.S_ISREG)
        return os.fdopen(fd, "rb")
    except Exception:
        os.close(fd)
        raise


def _publish(name, value):
    with open("pending", "x") as stream:
        json.dump(value, stream)
        stream.flush()
        os.fsync(stream.fileno())
    os.replace("pending", name)


def _fail():
    for name in ("input", "output", "pending"):
        Path(name).unlink(missing_ok=True)
    os.replace("manifest", "failed")


def _worker(manifest):
    args = {"gzip": ["/usr/bin/gzip", "-n", "-c"], "hash-file": ["/usr/bin/sha256sum"]}
    container = "tachi-edge-file-" + manifest["job_id"]
    argv = [
        "docker", "run", "--rm", "-i", "--name=" + container, "--pull=never", "--network=none",
        "--read-only", "--pids-limit=16", "--memory=64m", "--cpus=0.5",
        "--cap-drop=ALL", "--security-opt=no-new-privileges", "--user=65534:65534",
        "--env=LC_ALL=C", "--label=tachi.dogfood=edge-" + manifest["job"],
        "--label=tachi.edge.job=" + manifest["job_id"], "--entrypoint=/usr/bin/timeout",
        manifest["image"], "-k", "1", "3600", *args[manifest["job"]],
    ]
    # File-backed stdin and discarded diagnostics leave only stdout to drain.
    with _open("input") as source, open("output", "xb") as output:
        with subprocess.Popen(argv, stdin=source, stdout=subprocess.PIPE) as process:
            try:
                size, digest = _copy(process.stdout, output, MAX_OUTPUT)
                if process.wait():
                    raise RuntimeError("Docker file job failed")
            finally:
                if process.poll() is None:
                    process.kill()
                    try:
                        subprocess.run(
                            ["docker", "rm", "-f", container],
                            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                            stderr=subprocess.DEVNULL, timeout=10, check=False,
                        )
                    except Exception:
                        pass
        output.flush()
        os.fsync(output.fileno())
    os.unlink("input")
    _publish("receipt", _receipt(manifest, size, digest))


def _submit(manifest):
    _publish("manifest", manifest)
    try:
        with open("input", "xb") as target:
            if _copy(sys.stdin.buffer, target, manifest["byte_size"]) != (
                    manifest["byte_size"], manifest["input_sha256"]):
                raise ValueError("input differs from manifest")
        read_fd, write_fd = os.pipe()
        try:
            pid = os.fork()
        except Exception:
            os.close(read_fd)
            os.close(write_fd)
            raise
        if pid:
            os.close(write_fd)
            with os.fdopen(read_fd, "rb") as ready:
                if ready.read(1) != b"1":
                    raise RuntimeError("detached Edge worker failed to start")
            return
    except Exception:
        _fail()
        raise
    os.close(read_fd)
    detached = False
    try:
        os.setsid()
        with open(os.devnull, "r+b") as null:
            for fd in range(3):
                os.dup2(null.fileno(), fd)
        try:
            os.write(write_fd, b"1")
        except BrokenPipeError:
            pass
        os.close(write_fd)
        write_fd = -1
        detached = True
        _worker(manifest)
    except Exception:
        if write_fd >= 0:
            os.close(write_fd)
        if detached:
            _fail()
    finally:
        os._exit(0)


def _remote():
    line = sys.stdin.buffer.readline(CONTROL + 1)
    if len(line) > CONTROL or not line.endswith(b"\n"):
        raise ValueError("invalid control frame")
    action, manifest, wait = json.loads(line)
    _validate(manifest)
    if action not in ("submit", "ack", "fetch") or type(wait) is not int or not 0 <= wait <= 60:
        raise ValueError("invalid file operation")
    path = "/tmp/tachi-edge-file-" + manifest["job_id"]
    os.umask(0o077)
    if action == "submit":
        os.mkdir(path, 0o700)
    try:
        directory = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    except FileNotFoundError:
        if action == "ack":
            print("ok")
            return
        raise
    _private(directory, stat.S_ISDIR)
    os.fchdir(directory)
    os.close(directory)
    if action == "submit":
        _submit(manifest)
        print("ok")
        return

    if action == "ack" and not os.listdir("."):
        os.rmdir(path)
        print("ok")
        return

    acked = False
    try:
        reservation = _open("manifest")
    except FileNotFoundError:  # Failure or an interrupted ack atomically renames the reservation.
        try:
            reservation = _open("failed")
        except FileNotFoundError:
            if action != "ack":
                raise
            reservation = _open("acked")
            acked = True
    with reservation:
        stored = json.loads(reservation.read(CONTROL))
        _validate(stored)
        if stored != manifest:
            raise ValueError("manifest mismatch")

    if acked:
        for name in ("output", "receipt", "input", "pending", "acked"):
            Path(name).unlink(missing_ok=True)
        os.rmdir(path)
        print("ok")
        return

    deadline = time.monotonic() + wait
    while not Path("failed").exists() and not Path("receipt").exists():
        if action == "ack":
            raise RuntimeError("job still running")
        if time.monotonic() >= deadline:
            print("pending")
            return
        time.sleep(0.2)

    if Path("failed").exists():
        if action == "fetch":
            print("failed")
            return
        os.replace("failed", "acked")
    else:
        with _open("receipt") as stream:
            receipt = json.loads(stream.read(CONTROL))
        _check(receipt, manifest)
        with _open("output") as stream:
            target = None
            if action == "fetch":
                print(json.dumps(receipt), flush=True)
                target = sys.stdout.buffer
            if _copy(stream, target, MAX_OUTPUT) != (receipt["output_size"], receipt["output_sha256"]):
                raise ValueError("invalid output")
        if action == "fetch":
            return
        os.replace("manifest", "acked")
    for name in ("output", "receipt", "input", "pending", "acked"):
        Path(name).unlink(missing_ok=True)
    os.rmdir(path)
    print("ok")


_PROGRAM = (
    "import hashlib, json, os, re, stat, subprocess, sys, time\nfrom pathlib import Path\n"
    f"FILE_JOBS={FILE_JOBS!r}\nMAX_INPUT={MAX_INPUT}\nMAX_OUTPUT={MAX_OUTPUT}\nCHUNK={CHUNK}\nCONTROL={CONTROL}\n"
    + "\n".join(inspect.getsource(fn) for fn in (
        _private, _validate_manifest, _validate, _receipt, _check, _copy, _open, _publish,
        _fail, _worker, _submit, _remote,
    ))
    + """
try:
    _remote()
except Exception as error:
    sys.exit("Edge file operation failed: " + type(error).__name__)
"""
)


async def _exchange(process, action, manifest, wait, source, destination):
    process.stdin.write(json.dumps([action, manifest, wait]).encode() + b"\n")
    if source is not None:
        with source.open("rb") as stream:
            remaining = manifest["byte_size"]
            while block := stream.read(CHUNK):
                remaining -= len(block)
                if remaining < 0:
                    raise ValueError("input exceeds manifest")
                process.stdin.write(block)
                await process.stdin.drain()
    process.stdin.close()

    # A lost control response must not consume a full transfer timeout while
    # the caller is waiting to renew the claim.
    timeout = wait + 25 if action == "fetch" else 120
    line = await asyncio.wait_for(process.stdout.readline(), timeout)
    receipt = None
    if action == "fetch" and line not in (b"pending\n", b"failed\n"):
        receipt = json.loads(line)
        _check(receipt, manifest)
        size = receipt["output_size"]
        digest = hashlib.sha256()
        while size:
            block = await process.stdout.readexactly(min(size, CHUNK))
            destination.write(block)
            digest.update(block)
            size -= len(block)
        if digest.hexdigest() != receipt["output_sha256"]:
            raise ValueError("corrupt Edge file response")
    elif action != "fetch" and line != b"ok\n":
        raise ValueError("unconfirmed Edge file operation")
    if await process.stdout.read(1) or await process.wait():
        raise RuntimeError("SSH response failed")
    if line == b"failed\n":
        raise FileJobFailed(manifest["job_id"])
    return receipt


async def _session(host, manifest, action, wait=0, source=None, destination=None):
    _validate(manifest)
    if host != manifest["host"] or type(wait) is not int or not 0 <= wait <= 60:
        raise ValueError("unexpected Edge SSH host or wait")
    process = None
    try:
        process = await asyncio.create_subprocess_exec(
            "ssh", "-T", "-S", "none", "-oBatchMode=yes", "-oStrictHostKeyChecking=yes",
            "-oClearAllForwardings=yes", "-oForwardAgent=no", "-oForwardX11=no",
            "-oConnectTimeout=10", host, shlex.join(["python3", "-I", "-c", _PROGRAM]),
            stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, limit=CONTROL,
        )
        return await asyncio.wait_for(
            _exchange(process, action, manifest, wait, source, destination), 480 + wait)
    except FileJobFailed:
        raise
    except Exception as error:
        raise RuntimeError(f"Edge file {action} failed for {manifest['job_id']}") from error
    finally:
        if process is not None and process.returncode is None:
            process.kill()
            while await process.stdout.read(CHUNK):
                pass
            await process.wait()


def submit_file(host: str, manifest: dict, source: Path) -> None:
    asyncio.run(_session(host, manifest, "submit", source=source))


def fetch_file(host: str, manifest: dict, destination: Path, wait_seconds=0) -> dict | None:
    with tempfile.NamedTemporaryFile(dir=destination.parent, delete=False) as stream:
        temporary = Path(stream.name)
        try:
            receipt = asyncio.run(_session(host, manifest, "fetch", wait_seconds, destination=stream))
            if receipt is None:
                return None
            stream.flush()
            os.fsync(stream.fileno())
            stream.close()
            os.replace(temporary, destination)
            return receipt
        finally:
            temporary.unlink(missing_ok=True)


def ack_file(host: str, manifest: dict) -> None:
    asyncio.run(_session(host, manifest, "ack"))
