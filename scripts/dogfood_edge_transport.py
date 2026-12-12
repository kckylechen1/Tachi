"""One fixed Docker checksum job over two independent SSH sessions."""

from __future__ import annotations

import asyncio
import base64
import json
import re
import shlex
from collections.abc import Callable


# Only constant source goes through the login shell. All data travels on stdin.
_RUN = r"""
import base64, json, os, re, subprocess, tempfile

print("claim", flush=True)
image = input()
if not re.fullmatch(r"sha256:[0-9a-f]{64}", image):
    raise RuntimeError("invalid image ID")
payload = base64.b64decode(input(), validate=True)
print("heartbeat", flush=True)
if input() != "ok":
    raise RuntimeError("heartbeat rejected")

result = subprocess.run([
    "docker", "run", "--rm", "-i", "--pull=never", "--network=none",
    "--read-only", "--pids-limit=16", "--memory=64m", "--cpus=0.5",
    "--cap-drop=ALL", "--security-opt=no-new-privileges", "--user=65534:65534",
    "--label=tachi.dogfood=edge-checksum", "--entrypoint=/usr/bin/sha256sum", image,
], input=payload, stdout=subprocess.PIPE, timeout=30, check=True)
digest = re.fullmatch(rb"([0-9a-f]{64})  -\n", result.stdout)
if not digest:
    raise RuntimeError("unexpected sha256sum output")

with tempfile.NamedTemporaryFile(mode="w", dir="/tmp", prefix="tachi-edge-", delete=False) as f:
    try:
        json.dump(dict(sha256=digest[1].decode(), byte_size=len(payload)), f)
        f.close()
        print(f.name, flush=True)
        if input() != "park":
            raise RuntimeError("handoff rejected")
    except BaseException:
        os.unlink(f.name)
        raise
"""

_TAKE = r"""
import os, re, stat
path = input()
if not re.fullmatch(r"/tmp/tachi-edge-[a-z0-9_]{8}", path):
    raise RuntimeError("invalid receipt path")
try:
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
except FileNotFoundError:
    raise SystemExit
with os.fdopen(fd) as f:
    info = os.fstat(f.fileno())
    if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
        raise RuntimeError("unexpected receipt owner or mode")
    os.unlink(path)
    print(f.read(256))
"""


async def _session(host, program, exchange):
    process = await asyncio.create_subprocess_exec(
        "ssh", "-T", "-S", "none", "-oBatchMode=yes", "-oStrictHostKeyChecking=yes",
        "-oClearAllForwardings=yes", "-oForwardAgent=no", "-oForwardX11=no",
        "-oConnectTimeout=10", host, shlex.join(["python3", "-I", "-c", program]),
        stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, limit=512,
    )
    try:
        value = await exchange(process.stdin, process.stdout)
        process.stdin.close()
        if await process.stdout.read(1) or await process.wait():
            raise RuntimeError("unexpected output or failure in edge SSH session")
        return value
    finally:
        if process.returncode is None:
            process.kill()
            while await process.stdout.read(4096):
                pass
            await process.wait()


def run_edge(
    host: str, image: str, payload: bytes,
    on_claim: Callable[[], None], on_heartbeat: Callable[[], None],
    on_result: Callable[[dict], None],
) -> None:
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,127}", host):
        raise ValueError("expected a simple SSH host alias")
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", image):
        raise ValueError("expected an immutable Docker image ID")
    if not 1 <= len(payload) <= 65536:
        raise ValueError("expected 1..65536 bytes of synthetic input")

    path = None

    async def submit(writer, reader):
        nonlocal path
        if await reader.readline() != b"claim\n":
            raise RuntimeError("expected edge claim")
        on_claim()
        writer.write(image.encode() + b"\n" + base64.b64encode(payload) + b"\n")
        await writer.drain()
        if await reader.readline() != b"heartbeat\n":
            raise RuntimeError("expected edge heartbeat")
        on_heartbeat()
        writer.write(b"ok\n")
        line = await reader.readline()
        if not re.fullmatch(rb"/tmp/tachi-edge-[a-z0-9_]{8}\n", line):
            raise RuntimeError("expected private edge receipt")
        path = line
        writer.write(b"park\n")
        await writer.drain()

    async def recover(writer, reader):
        nonlocal path
        writer.write(path)
        line = await reader.readline()
        if line:
            path = None  # Edge unlinks before returning the receipt.
        return line

    async def transfer():
        try:
            await asyncio.wait_for(_session(host, _RUN, submit), timeout=55)
            return await asyncio.wait_for(_session(host, _TAKE, recover), timeout=20)
        except Exception:
            if path:
                # A failed handoff may have left a receipt. Discard it, never retry the job.
                try:
                    await asyncio.wait_for(_session(host, _TAKE, recover), timeout=15)
                except Exception as error:
                    raise RuntimeError(f"could not confirm cleanup of {path.decode().strip()}") from error
            raise

    receipt = json.loads(asyncio.run(transfer()))
    if not isinstance(receipt, dict):
        raise RuntimeError("invalid edge receipt")
    on_result(receipt)
