#!/usr/bin/env python3
"""
Deprecated wrapper for `tachi mcp install`.

MCP host configuration now lives natively in the `tachi` binary so users do not
need Python 3 or a local repository checkout. This script prints the equivalent
`tachi mcp install` command and delegates to `tachi` when found on PATH.
"""

import shlex
import shutil
import subprocess
import sys


def _has_flag(argv, flag):
    return any(arg == flag or arg.startswith(f"{flag}=") for arg in argv)


def build_tachi_args(argv):
    args = list(argv)
    if any(arg in ("-h", "--help") for arg in args):
        return args
    if not _has_flag(args, "--agent"):
        args = ["--agent", "all", *args]
    return args


def format_equivalent_command(tachi_args):
    return shlex.join(["tachi", "mcp", "install", *tachi_args])


def main(argv=None):
    raw_args = list(sys.argv[1:] if argv is None else argv)
    tachi_args = build_tachi_args(raw_args)
    equivalent = format_equivalent_command(tachi_args)

    print(
        f"[deprecated] scripts/setup_agent_mcp.py is deprecated; run `{equivalent}` directly.",
        file=sys.stderr,
    )

    tachi_bin = shutil.which("tachi")
    if tachi_bin is not None:
        result = subprocess.run([tachi_bin, "mcp", "install", *tachi_args], check=False)
        return result.returncode

    print(equivalent)
    print(
        "Install `tachi` on PATH (for example `brew install tachi`) and run the command above.",
        file=sys.stderr,
    )
    return 1 if _has_flag(raw_args, "--apply") else 0


if __name__ == "__main__":
    sys.exit(main())
