#!/usr/bin/env python3
"""Opt-in Docker Edge checksum drill. Only the Mac speaks MCP."""

import argparse
import json
import os
import tempfile
from pathlib import Path

from tachi_edge import run


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tachi", type=Path, required=True)
    parser.add_argument("--ssh-host", required=True)
    parser.add_argument("--image", required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="tachi-edge-") as directory:
        root = Path(directory).resolve()
        source = root / "input"
        source.write_bytes(os.urandom(16384))
        node = root / "node.json"
        node.write_text(json.dumps(dict(schema="tachi.edge.node.v1", node="pilot", host=args.ssh_host,
                                       enabled=True, role="verifier", jobs={"sha256": args.image})))
        node.chmod(0o600)
        return run(args.tachi.resolve(strict=True), root / "state", node, job="sha256", source=source)


if __name__ == "__main__":
    raise SystemExit(main())
