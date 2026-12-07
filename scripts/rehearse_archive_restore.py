#!/usr/bin/env python3
"""Stage a standalone SQLite archive for restore acceptance on a disposable copy."""

import argparse
import fcntl
import os
from pathlib import Path
import signal
import sqlite3
import stat
import subprocess
import sys
import tempfile
from contextlib import closing


def archive_identity(source, fd):
    info = os.fstat(fd)
    if not stat.S_ISREG(info.st_mode) or not os.path.samestat(info, source.stat()):
        raise ValueError("expected the same regular archive throughout restore")
    for suffix in ("-wal", "-journal"):
        sidecar = Path(str(source) + suffix)
        if sidecar.exists() and sidecar.stat().st_size:
            raise ValueError("supply a standalone cold backup")
    return info.st_size, info.st_mtime_ns, info.st_ctime_ns


def copy_worker(source_fd, target_fd, size, timeout):
    # Keep a deadline even if the supervising process disappears.
    signal.alarm(timeout)
    with os.fdopen(source_fd, "rb") as src, os.fdopen(target_fd, "wb") as dst:
        remaining = size
        while remaining:
            block = src.read(min(1024 * 1024, remaining))
            if not block:
                raise ValueError("archive truncated during restore")
            dst.write(block)
            remaining -= len(block)


def stage_archive(source, destination, timeout=30):
    if timeout < 1:
        raise ValueError("timeout must be at least one second")
    source = Path(source).resolve(strict=True)
    destination = Path(destination).absolute()
    if destination.exists() or any(Path(str(destination) + s).exists()
                                   for s in ("-wal", "-shm", "-journal")):
        raise FileExistsError("use a fresh destination in a private rehearsal directory")
    with source.open("rb") as src:
        # The child inherits this same lock. A replacement supervisor cannot
        # start another copy while an orphan still holds the archive open.
        fcntl.flock(src, fcntl.LOCK_EX | fcntl.LOCK_NB)
        identity = archive_identity(source, src.fileno())
        if not identity[0]:
            raise ValueError("empty archive")
        for attempt in range(2):
            with tempfile.NamedTemporaryFile(dir=destination.parent) as tmp:
                src.seek(0)
                argv = [sys.executable, __file__, "--worker", str(src.fileno()),
                        str(tmp.fileno()), str(identity[0]), str(timeout)]
                try:
                    # run() kills AND waits for its direct child on timeout.
                    result = subprocess.run(argv, pass_fds=(src.fileno(), tmp.fileno()),
                                            timeout=timeout, check=False)
                except subprocess.TimeoutExpired:
                    if attempt:
                        raise
                    continue
                if result.returncode == -signal.SIGALRM and not attempt:
                    continue
                result.check_returncode()
                if archive_identity(source, src.fileno()) != identity:
                    raise ValueError("archive changed during restore")
                uri = Path(tmp.name).as_uri() + "?mode=ro&immutable=1"
                with closing(sqlite3.connect(uri, uri=True)) as db:
                    db.execute("SELECT count(*) FROM sqlite_schema").fetchone()
                # Publish only a complete, readable copy, without overwriting.
                os.link(tmp.name, destination)
                return


if __name__ == "__main__":
    if sys.argv[1:2] == ["--worker"]:
        copy_worker(*map(int, sys.argv[2:]))
    else:
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument("archive", type=Path)
        parser.add_argument("destination", type=Path)
        parser.add_argument("--timeout", type=int, default=30, help="seconds per copy attempt")
        args = parser.parse_args()
        stage_archive(args.archive, args.destination, args.timeout)
