#!/usr/bin/env python3
"""Manage private Hub node profiles and optionally inspect pinned images over SSH."""

import argparse
import asyncio
import json
import os
from pathlib import Path
import re
import shlex
import stat
import subprocess
import tempfile

from dogfood_edge_transport import _bounded
from tachi_edge_jobs import _unique_fields, profile_expired, validate_profile


# The login shell sees only this fixed program. Only authorized image IDs travel on stdin.
_PROBE = """
import json, os, platform, subprocess, sys
installed = []
for image in json.load(sys.stdin):
    try:
        result = subprocess.run(["docker", "image", "inspect", "--format", "{{.Id}}", image],
                                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=3)
    except (OSError, subprocess.TimeoutExpired):
        break
    if result.returncode == 0 and result.stdout.strip() == image.encode():
        installed.append(image)
print(json.dumps(dict(architecture=platform.machine(), cpu_count=os.cpu_count(),
                      memory_bytes=os.sysconf("SC_PHYS_PAGES") * os.sysconf("SC_PAGE_SIZE"),
                      installed_images=installed)))
"""


def probe(profile):
    images = sorted(set(profile["jobs"].values()))
    argv = [
        "ssh", "-T", "-S", "none", "-oBatchMode=yes", "-oStrictHostKeyChecking=yes",
        "-oClearAllForwardings=yes", "-oForwardAgent=no", "-oForwardX11=no",
        "-oConnectTimeout=10", profile["host"], shlex.join(["python3", "-I", "-c", _PROBE]),
    ]
    try:
        output, code = asyncio.run(_bounded(argv, json.dumps(images).encode(), 4096, 30,
                                            stderr=subprocess.DEVNULL))
        info = json.loads(output, object_pairs_hook=_unique_fields)
        if not (
            code == 0 and isinstance(info, dict)
            and info.keys() == {"architecture", "cpu_count", "memory_bytes", "installed_images"}
            and isinstance(info["architecture"], str)
            and re.fullmatch(r"[a-zA-Z0-9_.-]{1,64}", info["architecture"])
            and all(type(info[k]) is int and info[k] > 0 for k in ("cpu_count", "memory_bytes"))
            and isinstance(info["installed_images"], list)
            and all(image in images for image in info["installed_images"])
        ):
            raise ValueError("invalid probe response")
    except (OSError, RuntimeError, ValueError, RecursionError, asyncio.TimeoutError):
        return dict(online=False, available_jobs=[])
    jobs = sorted(job for job, image in profile["jobs"].items() if image in info["installed_images"])
    return dict(info, online=True, available_jobs=jobs)


def read_profile(path, *, registered):
    info = path.lstat()
    if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid()
            or info.st_mode & (0o077 if registered else 0o022)):
        raise ValueError("expected an operator-owned profile with safe permissions")
    profile = json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=_unique_fields)
    validate_profile(profile)
    if registered and path.name != profile["node"] + ".json":
        raise ValueError("registered node name does not match filename")
    return profile


def publish(path, profile):
    with tempfile.NamedTemporaryFile(dir=path.parent, mode="w", delete=False) as stream:
        temp = Path(stream.name)
        try:
            json.dump(profile, stream, sort_keys=True)
            stream.flush()
            os.fsync(stream.fileno())
            if profile["enabled"]:
                os.link(temp, path)  # Atomic create, including on case-insensitive volumes.
            else:
                temp.replace(path)
        finally:
            temp.unlink(missing_ok=True)
    directory = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)


def manage(args):
    root = args.registry
    if args.action == "register":
        root.mkdir(mode=0o700, exist_ok=True)
    info = root.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
        raise ValueError("expected a private, owner-only registry directory")
    root = root.resolve()
    if args.action == "register":
        profile = read_profile(args.node, registered=False)
        if profile_expired(profile):
            raise ValueError("cannot register an expired node")
        if not profile["enabled"]:
            raise ValueError("cannot register a disabled node")
        path = root / (profile["node"] + ".json")
        publish(path, profile)
        return dict(profile, path=str(path))

    nodes = []
    for path in sorted(root.iterdir()):
        if path.suffix != ".json":
            continue
        if args.action == "disable" and path.stem != args.name:
            continue
        profile = read_profile(path, registered=True)
        if args.action == "disable":
            profile["enabled"] = False
            publish(path, profile)
            return dict(profile, path=str(path))
        expired = profile_expired(profile)
        status = probe(profile) if args.probe and profile["enabled"] and not expired else dict(online=None)
        if "expires_at" in profile:
            status["expired"] = expired
        nodes.append(dict(profile, path=str(path), **status))
    if args.action == "disable":
        raise ValueError("node is not registered")
    return nodes


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    actions = parser.add_subparsers(dest="action", required=True)
    for action in ("register", "list", "disable"):
        command = actions.add_parser(action)
        command.add_argument("--registry", type=Path, required=True)
        if action == "register":
            command.add_argument("--node", type=Path, required=True)
        elif action == "disable":
            command.add_argument("--name", required=True)
        else:
            command.add_argument("--probe", action="store_true")
    try:
        print(json.dumps(manage(parser.parse_args()), sort_keys=True))
    except (OSError, ValueError, RecursionError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
