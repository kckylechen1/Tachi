#!/usr/bin/env python3
"""Offline Tachi harness snapshots. No daemon, Git checkout or access to the peer required."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import stat
import sys
from datetime import datetime, timezone
from pathlib import Path

if sys.version_info < (3, 11) or os.name != "posix":
    sys.exit("Tachi harness audit requires Python 3.11+ on macOS or Linux.")
import tomllib


SCHEMA = "tachi.harness_snapshot.v1"
MAX_BYTES = 2 * 1024 * 1024
MAX_ENTRIES = 4096
HEX = re.compile(r"[0-9a-f]{64}")
PIN = re.compile(r"[0-9a-f]{40}(?:[0-9a-f]{24})?")
NAME = re.compile(r"[a-zA-Z0-9][a-zA-Z0-9_@.+-]{0,95}")
STAMP = re.compile(
    rb"(?m)^<!-- tachi:instruction-sync v1 id=\S+ revision=\S+ "
    rb"source_sha256=[0-9a-f]{64} body_sha256=([0-9a-f]{64}) -->\n*\Z"
)
OVERLAY = b"\n<!-- tachi:machine-local:start -->\n"
END_OVERLAY = b"\n<!-- tachi:machine-local:end -->\n"

# Deliberately enumerate observable surfaces. Do not walk a home, skill package
# or plugin cache, or follow file paths and command lines from configuration.
RULES = {
    "shared/rule/constitution": ".agents/constitution/core.md",
    "shared/rule/AGENTS.md": ".agents/AGENTS.md",
    "shared/rule/tachi-capture": ".agents/rules/tachi-capture.md",
    "codex/rule/AGENTS.md": ".codex/AGENTS.md",
    "claude/rule/CLAUDE.md": ".claude/CLAUDE.md",
    "claude/rule/AGENTS.md": ".claude/AGENTS.md",
    "claude/rule/tachi-capture": ".claude/rules/tachi-capture.md",
    "gemini/rule/GEMINI.md": ".gemini/GEMINI.md",
    "antigravity/rule/AGENTS.md": ".gemini/config/AGENTS.md",
    "zcode/rule/AGENTS.md": ".zcode/AGENTS.md",
    "opencode/rule/AGENTS.md": ".config/opencode/AGENTS.md",
}
TOOLS = {
    "shared/tool/agents-sync": ".agents/bin/agents-sync",
    "shared/tool/agents-profile": ".agents/bin/agents-profile",
    "codex/tool/codex-explore": ".codex/bin/codex-explore",
    "codex/tool/codex-outcomes": ".codex/bin/codex-outcomes",
}
LIBRARIES = {
    "shared": ".agents", "codex": ".codex", "claude": ".claude",
    "gemini": ".gemini", "antigravity": ".gemini/config", "zcode": ".zcode",
    "cursor": ".cursor", "opencode": ".config/opencode",
}
CONFIGS = {
    "codex/config": ".codex/config.toml",
    "claude/config": ".claude/settings.json",
    "claude/user": ".claude.json",
    "claude/dot-mcp": ".claude/.mcp.json",
    "antigravity/config": ".gemini/config/mcp_config.json",
    "gemini/config": ".gemini/settings.json",
    "cursor/config": ".cursor/mcp.json",
    "opencode/config": ".config/opencode/opencode.json",
}
PROBLEMS = {"unreadable", "unsafe_link", "too_large", "invalid", "local_edit", "broken_link"}


class Problem(Exception):
    """A fixed reason, never an exception containing a path or input bytes."""


def sha(data):
    return hashlib.sha256(data).hexdigest()


def identifier(name):
    if not isinstance(name, str) or not name:
        raise ValueError
    if NAME.fullmatch(name) and not name.startswith(("sk-", "ghp_", "github_pat_", "xox")):
        return name
    return "id-" + sha(os.fsencode(name))[:20]


def pairs(items):
    obj = {}
    for key, value in items:
        if key in obj:
            raise ValueError
        obj[key] = value
    return obj


def reject_constant(_):
    raise ValueError


def parse_json(data):
    return json.loads(data.decode(), object_pairs_hook=pairs, parse_constant=reject_constant)


def read_fd(fd):
    meta = os.fstat(fd)
    if not stat.S_ISREG(meta.st_mode):
        raise Problem("unreadable")
    if meta.st_size > MAX_BYTES:
        raise Problem("too_large")
    with os.fdopen(fd, "rb", closefd=False) as stream:
        data = stream.read(MAX_BYTES + 1)
    if len(data) > MAX_BYTES:
        raise Problem("too_large")
    return data, bool(meta.st_mode & stat.S_IXUSR)


def approved(physical, logical):
    """Allow pinned shared sources and known skill aliases, never arbitrary link targets."""
    if physical == logical:
        return None
    path = physical.as_posix()
    if logical.as_posix() in RULES.values() and path == ".agents/rules/tachi-capture.md":
        return None
    if "skills" in logical.parts:
        if path == ".agents/skills" or re.fullmatch(
            r"(?:\.agents/skills|\.agents/mcp/[^/]+/skills|\.codex/skills/\.system)/[^/]+/SKILL\.md",
            path,
        ):
            return None
    parts = physical.parts
    if (len(parts) > 4 and parts[:2] == (".agents", "releases")
            and PIN.fullmatch(parts[2]) and parts[3] == "shared"):
        source = "/".join(parts[4:])
        if logical.as_posix() in RULES.values() and source == "rules/tachi-capture.md":
            return parts[2]
        if logical.as_posix() in TOOLS.values() and source == "bin/" + logical.name:
            return parts[2]
        if logical.parts[:2] == (".agents", "registry") and source == "registry/" + logical.name:
            return parts[2]
        host = logical.parts[0].lstrip(".")
        if source == f"adapters/{host}/" + "/".join(logical.parts[1:]):
            return parts[2]
    raise Problem("unsafe_link")


def read_target(home, relative, *, directory=False):
    logical = Path(relative)
    requested = home / logical
    missing = False
    try:
        resolved = requested.resolve(strict=True)
    except FileNotFoundError:
        # Missing optional targets are normal. A dangling agent or skill
        # directory would otherwise make all of its children appear absent.
        current = requested
        while current != home:
            if current.is_symlink() and not current.exists():
                raise Problem("broken_link") from None
            current = current.parent
        # A valid parent link can still leave the allowlist even when its
        # optional child is absent. Check the resolved prefix in that case.
        resolved = requested.resolve(strict=False)
        missing = True
    if not resolved.is_relative_to(home):
        raise Problem("unsafe_link")
    physical = resolved.relative_to(home)
    pin = approved(physical, logical)
    if missing:
        return None
    # Walk the *resolved* components without following any further links.
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
    fd = os.open(home, flags | os.O_DIRECTORY)
    try:
        for index, part in enumerate(physical.parts):
            is_dir = directory or index + 1 < len(physical.parts)
            child = os.open(part, flags | (os.O_DIRECTORY if is_dir else 0), dir_fd=fd)
            os.close(fd)
            fd = child
        if directory:
            names = os.listdir(fd)
            if len(names) > MAX_ENTRIES:
                raise Problem("too_large")
            if logical.name == "skills":
                names = [name for name in names if not stat.S_ISREG(
                    os.stat(name, dir_fd=fd, follow_symlinks=False).st_mode
                )]
            return sorted(names)
        data, executable = read_fd(fd)
        return data, executable, pin
    finally:
        os.close(fd)


def instruction(data, home):
    """Remove only a verified v1 stamp and its final, delimited machine layer."""
    if b"<!-- tachi:instruction-sync" in data:
        stamp = STAMP.search(data)
        if not stamp or data.count(b"<!-- tachi:instruction-sync") != 1:
            raise Problem("local_edit")
        data = data[:stamp.start()]
        if sha(data) != stamp[1].decode():
            raise Problem("local_edit")
        if data.endswith(END_OVERLAY) and data.count(OVERLAY) == 1:
            data = data.partition(OVERLAY)[0]
        return data.replace(os.fsencode(home), b"{{HOME}}")
    boundary = rb"(?=$|[/\s\x60'\"),;:>\]}])"
    return re.sub(re.escape(os.fsencode(home)) + boundary, b"{{HOME}}", data)


def mapping(value):
    if not isinstance(value, dict):
        raise ValueError
    return value


def typed(value, kind):
    if type(value) is not kind:
        raise ValueError
    return value


def mcp_transport(scope, server):
    """Classify the descriptor, without carrying its command or address forward."""
    fields = server.keys() & {"command", "httpUrl", "serverUrl", "url"}
    if len(fields) != 1:
        raise ValueError
    field = fields.pop()
    value = server[field]
    if field == "command" and scope == "opencode/config" and isinstance(value, list):
        if not value or not all(isinstance(arg, str) for arg in value):
            raise ValueError
        value = value[0]
    if not typed(value, str).strip():
        raise ValueError
    if field == "command":
        transport = "stdio"
    elif field == "url":
        transport = "sse" if scope == "gemini/config" or server.get("type") == "sse" else "http"
    elif (scope, field) in {("gemini/config", "httpUrl"), ("antigravity/config", "serverUrl")}:
        transport = "http"
    else:
        raise ValueError
    declared = server.get("type", transport)
    if scope == "opencode/config" and declared == ("local" if field == "command" else "remote"):
        return transport
    if declared != transport:
        raise ValueError
    return transport


def preferences(scope, data):
    """Only emit selected, typed fields. Exclude transport secrets and host addresses."""
    cfg = mapping(tomllib.loads(data.decode()) if scope == "codex/config" else parse_json(data))
    shared, local = {}, {}
    if scope == "codex/config":
        for name in ("model", "model_reasoning_effort", "model_verbosity", "personality",
                     "service_tier", "developer_instructions"):
            if name in cfg:
                shared[name] = typed(cfg[name], str)
        for name in ("model_context_window", "model_auto_compact_token_limit"):
            if name in cfg:
                local[name] = typed(cfg[name], int)
        agents = mapping(cfg.get("agents", {}))
        for name in ("default_subagent_model", "default_subagent_reasoning_effort"):
            if name in agents:
                shared["agents/" + name] = typed(agents[name], str)
        if "max_concurrent_threads_per_session" in agents:
            limit = agents["max_concurrent_threads_per_session"]
            local["agents/max_concurrent_threads_per_session"] = typed(limit, int)
        for key, feature in mapping(cfg.get("features", {})).items():
            enabled = feature.get("enabled", True) if isinstance(feature, dict) else feature
            shared["feature/" + identifier(key)] = typed(enabled, bool)
        skills = mapping(cfg.get("skills", {})).get("config", [])
        if not isinstance(skills, list):
            raise ValueError
        for skill in skills:
            entry = mapping(skill)
            path = Path(entry["path"])
            name = identifier(path.parent.name if path.name == "SKILL.md" else path.name)
            if "skill/" + name in shared:
                raise ValueError
            shared["skill/" + name] = typed(entry.get("enabled", True), bool)
    if scope == "claude/config":
        for name in ("model", "effortLevel", "autoCompactEnabled"):
            if name in cfg:
                shared[name] = typed(cfg[name], bool if name == "autoCompactEnabled" else str)
        for model, entry in mapping(cfg.get("modelSettings", {})).items():
            if "effortLevel" in mapping(entry):
                shared["effort/" + identifier(model)] = typed(entry["effortLevel"], str)
    if scope == "opencode/config":
        for name in ("model", "default_agent"):
            if name in cfg:
                shared[name] = typed(cfg[name], str)
        for name, role in mapping(cfg.get("agents", {})).items():
            for field in ("model", "mode", "hidden", "system"):
                if field in mapping(role):
                    kind = bool if field == "hidden" else str
                    shared[f"role/{identifier(name)}/{field}"] = typed(role[field], kind)
        plugins = cfg.get("plugins", [])
        if not isinstance(plugins, list):
            raise ValueError
        for item in plugins:
            package = item.get("package") if isinstance(item, dict) else item
            shared["plugin/" + identifier(package)] = True
    if scope in {"codex/config", "claude/config"}:
        key = "plugins" if scope == "codex/config" else "enabledPlugins"
        for plugin, entry in mapping(cfg.get(key, {})).items():
            enabled = mapping(entry).get("enabled", True) if key == "plugins" else entry
            shared["plugin/" + identifier(plugin)] = typed(enabled, bool)
    servers = cfg.get("mcp_servers" if scope == "codex/config" else "mcpServers", {})
    if scope == "opencode/config":
        mcp = mapping(cfg.get("mcp", {}))
        servers = mcp.get("servers", mcp)
    for name, server in mapping(servers).items():
        server = mapping(server)
        enabled = typed(server.get("enabled", True), bool)
        disabled = typed(server.get("disabled", False), bool)
        shared["mcp/" + identifier(name)] = [enabled and not disabled, mcp_transport(scope, server)]
    return shared, local


def capture(home):
    home = home.expanduser().resolve(strict=True)
    if not home.is_dir():
        raise ValueError
    shared, local, releases, issues = {}, {}, {}, {}

    def inspect(key, path, *, directory=False, required=False):
        try:
            result = read_target(home, path, directory=directory)
            if result is None:
                if required:
                    raise Problem("broken_link")
                return
            if directory:
                return result
            data, executable, release = result
            if key in CONFIGS:
                fields, overrides = preferences(key, data)
                for target, values in ((shared, fields), (local, overrides)):
                    for name, value in values.items():
                        target[f"{key}/{name}"] = sha(json.dumps(value, sort_keys=True).encode())
            elif key == "tachi/machine":
                local[key] = sha(data)
            else:
                if key in TOOLS:
                    data = bytes([executable]) + data
                elif path.endswith((".md", ".mdc")):
                    data = instruction(data, home)
                shared[key] = sha(data)
                if release:
                    releases[key] = release
        except Problem as error:
            issues[key] = str(error)
        except (OSError, RuntimeError):
            issues[key] = "unreadable"
        except (KeyError, ValueError, TypeError, OverflowError):
            issues[key] = "invalid"

    for key, path in {**RULES, **TOOLS, **CONFIGS, "tachi/machine": ".tachi/machine.local.md"}.items():
        inspect(key, path)
    for name in ("adapters", "capabilities", "packages"):
        inspect(f"shared/registry/{name}", f".agents/registry/{name}.json")
    for host, base in LIBRARIES.items():
        skills = base + "/skills"
        for name in inspect(host + "/skill", skills, directory=True) or []:
            if not name.startswith("."):
                inspect(f"{host}/skill/{identifier(name)}", f"{skills}/{name}/SKILL.md")
    for group, root, suffix in (
        ("codex/role", ".codex/agents", ".toml"),
        ("claude/role", ".claude/agents", ".md"),
        ("zcode/role", ".zcode/agents", ".md"),
        ("opencode/role", ".config/opencode/agents", ".md"),
        ("cursor/rule", ".cursor/rules", ".mdc"),
    ):
        for name in inspect(group, root, directory=True) or []:
            if not name.startswith(".") and name.endswith(suffix):
                inspect(f"{group}/{identifier(name)}", f"{root}/{name}", required=True)
    return validate({
        "schema_version": SCHEMA, "captured_at": datetime.now(timezone.utc).isoformat(),
        "shared": shared, "local": local, "releases": releases, "issues": issues,
    })


def validate(doc):
    if set(mapping(doc)) != {"schema_version", "captured_at", "shared", "local", "releases", "issues"}:
        raise ValueError
    if doc["schema_version"] != SCHEMA or datetime.fromisoformat(doc["captured_at"]).tzinfo is None:
        raise ValueError
    for field in ("shared", "local", "releases", "issues"):
        values = mapping(doc[field])
        if len(values) > MAX_ENTRIES:
            raise ValueError
        for key, value in values.items():
            parts = key.split("/")
            if not (2 <= len(parts) <= 5 and all(NAME.fullmatch(part) for part in parts)):
                raise ValueError
            if field == "issues":
                if value not in PROBLEMS:
                    raise ValueError
            elif field == "releases":
                if key not in doc["shared"] or not PIN.fullmatch(value):
                    raise ValueError
            elif not HEX.fullmatch(value):
                raise ValueError
    if doc["local"].keys() & doc["shared"].keys():
        raise ValueError
    return doc


def load_snapshot(path):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    try:
        data, _ = read_fd(fd)
        return validate(parse_json(data))
    finally:
        os.close(fd)


def compare(baseline, peer):
    left, right = baseline["shared"], peer["shared"]
    problems = {"baseline": baseline["issues"], "peer": peer["issues"]}
    blocked = baseline["issues"].keys() | peer["issues"].keys()

    def covered(key):
        return not any(key == prefix or key.startswith(prefix + "/") for prefix in blocked)

    missing, extra, changed, equal = [], [], [], 0
    for key in sorted(left.keys() | right.keys()):
        if not covered(key):
            continue
        if key not in left:
            extra.append(key)
        elif key not in right:
            missing.append(key)
        elif left[key] != right[key]:
            changed.append(key)
        else:
            equal += 1
    local = sorted(k for k in baseline["local"].keys() | peer["local"].keys()
                   if covered(k) and baseline["local"].get(k) != peer["local"].get(k))
    pins = {
        k: {"baseline": baseline["releases"].get(k), "peer": peer["releases"].get(k)}
        for k in sorted(left.keys() & right.keys())
        if covered(k) and baseline["releases"].get(k) != peer["releases"].get(k)
    }
    status = "different" if missing or extra or changed else "aligned"
    if blocked or not (left or right):
        status = "incomplete"
    return {
        "schema_version": "tachi.harness_comparison.v1", "status": status, "equal": equal,
        "missing": missing, "extra": extra, "changed": changed, "local_differences": local,
        "release_differences": pins, "issues": problems,
    }


def human(report):
    print(f"Tachi harness comparison — {report['status']}")
    print(f"Shared entries: {report['equal']} equal, {len(report['changed'])} changed, "
          f"{len(report['missing'])} missing, {len(report['extra'])} extra")
    for group, title in (
        ("missing", "Missing on peer"), ("extra", "Only on peer"),
        ("changed", "Different on peer"), ("local_differences", "Machine-local (informational)"),
    ):
        if report[group]:
            print(title)
            for key in report[group]:
                print("  " + key)
    if report["release_differences"]:
        print("Release links (informational)")
        for key, pins in report["release_differences"].items():
            before = (pins["baseline"] or "unpinned")[:12]
            after = (pins["peer"] or "unpinned")[:12]
            print(f"  {key}  {before} -> {after}")
    for side, issues in report["issues"].items():
        for key in sorted(issues):
            print(f"Unverified on {side}  {key} ({issues[key]})")
    if report["status"] == "incomplete" and not any(report["issues"].values()):
        print("No shared entries found in either inventory.")


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    commands = parser.add_subparsers(dest="action", required=True)
    snapshot = commands.add_parser("snapshot", help="Read allowlisted files and print JSON", allow_abbrev=False)
    snapshot.add_argument("--home", type=Path, help="Home to inspect (default: current user)")
    snapshot.add_argument("--output", type=Path, help="Create a new private JSON file instead of printing")
    diff = commands.add_parser("compare", help="Compare a baseline to another inventory or this Mac", allow_abbrev=False)
    diff.add_argument("baseline", type=Path)
    diff.add_argument("peer", type=Path, nargs="?", help="Peer JSON (default: inspect this Mac)")
    diff.add_argument("--home", type=Path, help="Inspect this home instead of the current user's")
    diff.add_argument("--check", action="store_true", help="Fail on shared differences or incomplete coverage")
    diff.add_argument("--json", action="store_true", help="Print the comparison as JSON")
    args = parser.parse_args()
    if args.action == "compare" and args.peer is not None and args.home is not None:
        parser.error("--home cannot be used with a peer snapshot")
    if args.action == "snapshot":
        result = capture(args.home or Path.home())
        text = json.dumps(result, indent=2, sort_keys=True) + "\n"
        if len(text) > MAX_BYTES:
            raise Problem("too_large")
        if args.output is None:
            sys.stdout.write(text)
        else:
            fd = os.open(args.output, os.O_CREAT | os.O_WRONLY | os.O_EXCL, 0o600)
            with os.fdopen(fd, "w", encoding="utf-8") as stream:
                stream.write(text)
            print(f"Saved private snapshot ({len(result['shared'])} shared, "
                  f"{len(result['local'])} local, {len(result['issues'])} unverified).", file=sys.stderr)
        return 0

    baseline = load_snapshot(args.baseline)
    peer = load_snapshot(args.peer) if args.peer else capture(args.home or Path.home())
    report = compare(baseline, peer)
    if args.json:
        print(json.dumps(report, indent=2, sort_keys=True))
    else:
        human(report)
    return int(args.check and report["status"] != "aligned")


if __name__ == "__main__":
    try:
        sys.exit(main())
    except FileExistsError:
        sys.exit("Output already exists. Choose a new file.")
    except (OSError, RuntimeError, TypeError, ValueError, Problem, OverflowError):
        sys.exit("Cannot read this home or snapshot, validate its format, or create the requested output.")
