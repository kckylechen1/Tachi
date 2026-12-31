#!/usr/bin/env python3
"""Check that release-facing Tachi version fields stay in sync."""

from __future__ import annotations

from collections import deque
from pathlib import Path, PurePosixPath
import re
import sys

try:
    import tomllib
except ModuleNotFoundError:
    tomllib = None


ROOT = Path(__file__).resolve().parents[1]

RELEASE_ANCHOR_MEMBER = "crates/tachi-server"
RELEASE_ANCHOR_MANIFEST = f"{RELEASE_ANCHOR_MEMBER}/Cargo.toml"

# Non-release internal test crates that stay in the Cargo workspace but do not
# ship in release artifacts. Every entry must exist in root Cargo.toml
# [workspace].members and must not be a runtime dependency of tachi-server.
EXEMPT_WORKSPACE_MEMBERS: frozenset[str] = frozenset(
    {
        "crates/tachi-contract-tests",
        "crates/tachi-bootstrap-tests",
        "crates/tachi-delivery-tests",
        "crates/tachi-vault-tests",
    }
)


def read(path: str) -> str:
    return (ROOT / path).read_text(encoding="utf-8")


def _normalize_member_path(raw: str) -> str:
    cleaned = raw.strip().replace("\\", "/")
    if not cleaned:
        raise ValueError("Cargo.toml: empty workspace member entry")
    normalized = PurePosixPath(cleaned).as_posix()
    if normalized in ("", "."):
        raise ValueError(f"Cargo.toml: invalid workspace member entry {raw!r}")
    return normalized


def _decode_toml_string(raw: str, basic: bool, multiline: bool = False) -> str:
    if multiline:
        raw = raw.removeprefix("\r\n").removeprefix("\n")
    if not basic:
        return raw
    out: list[str] = []
    pos = 0
    escapes = {"b": "\b", "t": "\t", "n": "\n", "f": "\f", "r": "\r", '"': '"', "\\": "\\"}
    while pos < len(raw):
        ch = raw[pos]
        pos += 1
        if ch != "\\":
            out.append(ch)
            continue
        if pos == len(raw):
            raise ValueError("unterminated TOML escape")
        escape = raw[pos]
        pos += 1
        if multiline and escape in " \t\r\n":
            start = pos - 1
            while pos < len(raw) and raw[pos] in " \t\r\n":
                pos += 1
            if "\n" not in raw[start:pos]:
                raise ValueError("TOML continuation requires a newline")
        elif escape in escapes:
            out.append(escapes[escape])
        elif escape in ("u", "U"):
            size = 4 if escape == "u" else 8
            digits = raw[pos:pos + size]
            if len(digits) != size or not re.fullmatch(r"[0-9a-fA-F]+", digits):
                raise ValueError("invalid TOML Unicode escape")
            codepoint = int(digits, 16)
            if codepoint > 0x10FFFF or 0xD800 <= codepoint <= 0xDFFF:
                raise ValueError("invalid TOML Unicode scalar")
            out.append(chr(codepoint))
            pos += size
        else:
            raise ValueError("invalid TOML escape")
    return "".join(out)


def _toml_key(raw: str) -> str:
    raw = raw.strip()
    if len(raw) >= 2 and raw[0] in ('"', "'") and raw[-1] == raw[0]:
        return _decode_toml_string(raw[1:-1], raw[0] == '"')
    return raw


def _read_toml_string(text: str, pos: int) -> tuple[str, int]:
    length = len(text)
    if text[pos : pos + 3] in ('"""', "'''"):
        delimiter = text[pos : pos + 3]
        is_basic = delimiter == '"""'
        pos += 3
        val_start = pos
        while pos < length:
            if is_basic and text[pos] == "\\" and pos + 1 < length:
                pos += 2
                continue
            if text[pos : pos + 3] == delimiter:
                val_str = text[val_start:pos]
                return _decode_toml_string(val_str, is_basic, True), pos + 3
            pos += 1
        raise ValueError("unterminated TOML multiline string")

    delimiter = text[pos]
    pos += 1
    val_chars: list[str] = []
    while pos < length:
        c = text[pos]
        if delimiter == '"' and c == "\\" and pos + 1 < length:
            val_chars.append(c)
            pos += 1
            val_chars.append(text[pos])
            pos += 1
        elif c == delimiter:
            return _decode_toml_string("".join(val_chars), delimiter == '"'), pos + 1
        else:
            val_chars.append(c)
            pos += 1
    raise ValueError("unterminated TOML string")


def _skip_toml_ws_and_comments(text: str, pos: int) -> int:
    length = len(text)
    while pos < length:
        ch = text[pos]
        if ch in " \t\r\n":
            pos += 1
        elif ch == "#":
            while pos < length and text[pos] != "\n":
                pos += 1
        else:
            break
    return pos


def _skip_toml_value(text: str, pos: int) -> int:
    length = len(text)
    if pos >= length:
        return pos
    val_ch = text[pos]
    if val_ch in ('"', "'"):
        _, pos = _read_toml_string(text, pos)
        return pos
    if val_ch in ("[", "{"):
        open_ch = val_ch
        close_ch = "]" if open_ch == "[" else "}"
        depth = 0
        while pos < length:
            c = text[pos]
            if c == "#":
                while pos < length and text[pos] != "\n":
                    pos += 1
                continue
            if c == open_ch:
                depth += 1
                pos += 1
            elif c == close_ch:
                depth -= 1
                pos += 1
                if depth == 0:
                    return pos
            elif c in ('"', "'"):
                _, pos = _read_toml_string(text, pos)
            else:
                pos += 1
        raise ValueError(f"unterminated TOML {open_ch}...{close_ch}")
    while pos < length and text[pos] not in "\r\n#,}]":
        pos += 1
    return pos


def _split_toml_table_header(raw: str) -> list[str]:
    segments: list[str] = []
    pos = 0
    length = len(raw)
    while pos < length:
        while pos < length and raw[pos] in " \t":
            pos += 1
        if pos >= length:
            break
        if raw[pos] in ('"', "'"):
            seg, pos = _read_toml_string(raw, pos)
            segments.append(seg)
            while pos < length and raw[pos] in " \t":
                pos += 1
            if pos < length and raw[pos] == ".":
                pos += 1
        else:
            start = pos
            while pos < length and raw[pos] != ".":
                pos += 1
            seg = raw[start:pos].strip()
            if seg:
                segments.append(seg)
            if pos < length and raw[pos] == ".":
                pos += 1
    return segments


def _parse_toml_string_array(text: str, pos: int) -> tuple[list[str], int]:
    if pos >= len(text) or text[pos] != "[":
        raise ValueError("expected TOML array")
    pos += 1
    items: list[str] = []
    length = len(text)
    while pos < length:
        pos = _skip_toml_ws_and_comments(text, pos)
        if pos >= length:
            break
        if text[pos] == "]":
            return items, pos + 1
        if text[pos] not in ('"', "'"):
            raise ValueError("expected string element in TOML array")
        value, pos = _read_toml_string(text, pos)
        items.append(value)
        pos = _skip_toml_ws_and_comments(text, pos)
        if pos < length and text[pos] == ",":
            pos += 1
        elif pos < length and text[pos] == "]":
            return items, pos + 1
        else:
            raise ValueError("expected ',' or ']' in TOML array")
    raise ValueError("unterminated TOML array")


def _parse_toml_inline_table_path(text: str, pos: int) -> tuple[str | None, int]:
    if pos >= len(text) or text[pos] != "{":
        raise ValueError("expected TOML inline table")
    pos += 1
    length = len(text)
    path_val: str | None = None
    while pos < length:
        pos = _skip_toml_ws_and_comments(text, pos)
        if pos >= length:
            break
        if text[pos] == "}":
            return path_val, pos + 1
        if text[pos] in ('"', "'"):
            key, pos = _read_toml_string(text, pos)
        else:
            key_start = pos
            while pos < length and text[pos] not in " \t\r\n=,{}#":
                pos += 1
            key = _toml_key(text[key_start:pos])
        pos = _skip_toml_ws_and_comments(text, pos)
        if pos >= length or text[pos] != "=":
            raise ValueError("expected '=' in TOML inline table")
        pos += 1
        pos = _skip_toml_ws_and_comments(text, pos)
        if pos >= length:
            break
        if key == "path" and text[pos] in ('"', "'"):
            path_val, pos = _read_toml_string(text, pos)
        else:
            pos = _skip_toml_value(text, pos)
        pos = _skip_toml_ws_and_comments(text, pos)
        if pos < length and text[pos] == ",":
            pos += 1
        elif pos < length and text[pos] == "}":
            return path_val, pos + 1
    raise ValueError("unterminated TOML inline table")


def _parse_toml_package_fields(text: str) -> tuple[bool, dict[str, str]]:
    pos = 0
    length = len(text)
    current_section: str | None = None
    package_fields: dict[str, str] = {}
    found_package_header = False

    while pos < length:
        ch = text[pos]
        if ch in " \t\r\n":
            pos += 1
            continue
        if ch == "#":
            while pos < length and text[pos] != "\n":
                pos += 1
            continue

        if ch == "[":
            is_double = pos + 1 < length and text[pos + 1] == "["
            end_bracket = "]]" if is_double else "]"
            header_end = text.find(end_bracket, pos + (2 if is_double else 1))
            if header_end == -1:
                break
            raw_sec = _toml_key(text[pos + (2 if is_double else 1) : header_end])
            if raw_sec == "package" and not is_double:
                if found_package_header:
                    raise ValueError("duplicate [package] table")
                found_package_header = True
            current_section = raw_sec if not is_double else None
            pos = header_end + (2 if is_double else 1)
            while pos < length and text[pos] != "\n":
                if text[pos] == "#":
                    while pos < length and text[pos] != "\n":
                        pos += 1
                    break
                pos += 1
            continue

        key_start = pos
        while pos < length and text[pos] not in " \t\r\n=#([":
            pos += 1
        key = _toml_key(text[key_start:pos])
        if current_section == "package" and key in package_fields:
            raise ValueError(f"duplicate package.{key}")

        while pos < length and text[pos] in " \t":
            pos += 1

        if pos < length and text[pos] == "=":
            pos += 1
            while pos < length and text[pos] in " \t":
                pos += 1
            if pos >= length:
                break

            val_ch = text[pos]
            if val_ch in ('"', "'"):
                decoded, pos = _read_toml_string(text, pos)
                if current_section == "package":
                    package_fields[key] = decoded
            elif val_ch in ("[", "{"):
                pos = _skip_toml_value(text, pos)
            else:
                while pos < length and text[pos] not in "\r\n#":
                    pos += 1
        else:
            pos += 1

    return found_package_header, package_fields


def _parse_toml_workspace_members(text: str) -> list[str]:
    pos = 0
    length = len(text)
    in_workspace = False
    found_workspace = False
    members: list[str] | None = None

    while pos < length:
        pos = _skip_toml_ws_and_comments(text, pos)
        if pos >= length:
            break
        if text[pos] == "[":
            is_double = pos + 1 < length and text[pos + 1] == "["
            end_bracket = "]]" if is_double else "]"
            header_end = text.find(end_bracket, pos + (2 if is_double else 1))
            if header_end == -1:
                raise ValueError("Cargo.toml: unterminated TOML table header")
            segments = _split_toml_table_header(
                text[pos + (2 if is_double else 1) : header_end]
            )
            if not is_double and segments == ["workspace"]:
                if found_workspace:
                    raise ValueError("Cargo.toml: duplicate [workspace] table")
                found_workspace = True
                in_workspace = True
            else:
                in_workspace = False
            pos = header_end + (2 if is_double else 1)
            while pos < length and text[pos] != "\n":
                pos += 1
            continue

        if text[pos] in ('"', "'"):
            key, pos = _read_toml_string(text, pos)
        else:
            key_start = pos
            while pos < length and text[pos] not in " \t\r\n=#":
                pos += 1
            key = _toml_key(text[key_start:pos])

        while pos < length and text[pos] in " \t":
            pos += 1
        if pos >= length or text[pos] != "=":
            while pos < length and text[pos] != "\n":
                pos += 1
            continue

        pos += 1
        while pos < length and text[pos] in " \t":
            pos += 1
        if in_workspace and key == "members":
            if members is not None:
                raise ValueError("Cargo.toml: duplicate workspace.members")
            members, pos = _parse_toml_string_array(text, pos)
        else:
            pos = _skip_toml_value(text, pos)

    if not found_workspace:
        raise ValueError("Cargo.toml: missing [workspace]")
    if members is None:
        raise ValueError("Cargo.toml: missing workspace.members")
    return members


def _parse_toml_runtime_dep_paths(text: str) -> list[str]:
    pos = 0
    length = len(text)
    section_mode: str | None = None
    paths: list[str] = []

    while pos < length:
        pos = _skip_toml_ws_and_comments(text, pos)
        if pos >= length:
            break
        if text[pos] == "[":
            is_double = pos + 1 < length and text[pos + 1] == "["
            end_bracket = "]]" if is_double else "]"
            header_end = text.find(end_bracket, pos + (2 if is_double else 1))
            if header_end == -1:
                break
            segments = _split_toml_table_header(
                text[pos + (2 if is_double else 1) : header_end]
            )
            if is_double:
                section_mode = None
            elif segments == ["dependencies"] or (
                len(segments) == 3 and segments[0] == "target" and segments[2] == "dependencies"
            ):
                section_mode = "table"
            elif (len(segments) == 2 and segments[0] == "dependencies") or (
                len(segments) == 4 and segments[0] == "target" and segments[2] == "dependencies"
            ):
                section_mode = "subtable"
            else:
                section_mode = None
            pos = header_end + (2 if is_double else 1)
            while pos < length and text[pos] != "\n":
                pos += 1
            continue

        if text[pos] in ('"', "'"):
            key, pos = _read_toml_string(text, pos)
        else:
            key_start = pos
            while pos < length and text[pos] not in " \t\r\n=#":
                pos += 1
            key = _toml_key(text[key_start:pos])

        while pos < length and text[pos] in " \t":
            pos += 1
        if pos >= length or text[pos] != "=":
            while pos < length and text[pos] != "\n":
                pos += 1
            continue

        pos += 1
        while pos < length and text[pos] in " \t":
            pos += 1
        if pos >= length:
            break

        if section_mode == "table" and text[pos] == "{":
            dep_path, pos = _parse_toml_inline_table_path(text, pos)
            if dep_path:
                paths.append(dep_path)
        elif section_mode == "subtable" and key == "path" and text[pos] in ('"', "'"):
            dep_path, pos = _read_toml_string(text, pos)
            if dep_path:
                paths.append(dep_path)
        else:
            pos = _skip_toml_value(text, pos)

    return paths


def workspace_members() -> list[str]:
    if tomllib is not None:
        with (ROOT / "Cargo.toml").open("rb") as fh:
            data = tomllib.load(fh)
        workspace = data.get("workspace")
        if not isinstance(workspace, dict):
            raise ValueError("Cargo.toml: missing [workspace]")
        raw_members = workspace.get("members")
        if not isinstance(raw_members, list) or not all(
            isinstance(item, str) for item in raw_members
        ):
            raise ValueError("Cargo.toml: missing workspace.members list")
    else:
        raw_members = _parse_toml_workspace_members(read("Cargo.toml"))

    if not raw_members:
        raise ValueError("Cargo.toml: workspace.members is empty")

    members: list[str] = []
    seen: set[str] = set()
    for raw in raw_members:
        normalized = _normalize_member_path(raw)
        if normalized in seen:
            raise ValueError(f"Cargo.toml: duplicate workspace member {normalized}")
        seen.add(normalized)
        members.append(normalized)
    return members


def cargo_runtime_dep_paths(path: str) -> list[str]:
    if tomllib is not None:
        with (ROOT / path).open("rb") as fh:
            data = tomllib.load(fh)
        paths: list[str] = []
        dep_tables: list[object] = [data.get("dependencies")]
        targets = data.get("target")
        if isinstance(targets, dict):
            for target_cfg in targets.values():
                if isinstance(target_cfg, dict):
                    dep_tables.append(target_cfg.get("dependencies"))
        for table in dep_tables:
            if not isinstance(table, dict):
                continue
            for spec in table.values():
                if isinstance(spec, dict):
                    dep_path = spec.get("path")
                    if isinstance(dep_path, str) and dep_path.strip():
                        paths.append(dep_path.strip())
        return paths

    return _parse_toml_runtime_dep_paths(read(path))


def runtime_dependency_members(anchor_member: str) -> set[str]:
    resolved_root = ROOT.resolve()
    queue: deque[str] = deque([anchor_member])
    visited: set[str] = {anchor_member}
    runtime_deps: set[str] = set()

    while queue:
        member = queue.popleft()
        manifest_path = f"{member}/Cargo.toml"
        if not (ROOT / manifest_path).is_file():
            continue
        for dep_path in cargo_runtime_dep_paths(manifest_path):
            resolved_dep = (ROOT / member / dep_path).resolve()
            try:
                rel = resolved_dep.relative_to(resolved_root).as_posix()
            except ValueError:
                continue
            if rel in ("", "."):
                continue
            runtime_deps.add(rel)
            if rel not in visited:
                visited.add(rel)
                queue.append(rel)
    return runtime_deps


def cargo_package(path: str) -> tuple[str, str]:
    if tomllib is not None:
        with (ROOT / path).open("rb") as fh:
            data = tomllib.load(fh)
        package = data.get("package")
        if not isinstance(package, dict):
            raise ValueError(f"{path}: missing [package]")

        name = str(package.get("name", "")).strip()
        version = str(package.get("version", "")).strip()
        if not name:
            raise ValueError(f"{path}: missing package.name")
        if not version:
            raise ValueError(f"{path}: missing package.version")
        return name, version

    found_package, fields = _parse_toml_package_fields(read(path))
    if not found_package:
        raise ValueError(f"{path}: missing [package]")
    name = fields.get("name", "").strip()
    if not name:
        raise ValueError(f"{path}: missing package.name")
    version = fields.get("version", "").strip()
    if not version:
        raise ValueError(f"{path}: missing package.version")
    return name, version


def cargo_lock_versions(names: set[str]) -> dict[str, str]:
    versions: dict[str, str] = {}
    for block in read("Cargo.lock").split("[[package]]")[1:]:
        fields: dict[str, str] = {}
        external = False
        for line in block.splitlines():
            external |= line.partition("=")[0].strip() == "source"
            match = re.match(r'^\s*(name|version|source)\s*=\s*"([^"\\]*)"\s*(?:#.*)?$', line)
            if match:
                fields[match[1]] = match[2]
        name = fields.get("name")
        if name in names and not external:
            if name in versions:
                raise ValueError(f"Cargo.lock: duplicate workspace package {name}")
            versions[name] = fields.get("version", "")
    return versions


def require_match(label: str, got: str, expected: str, errors: list[str]) -> None:
    if got != expected:
        errors.append(f"{label}: expected {expected}, got {got}")


def require_contains(label: str, text: str, needle: str, errors: list[str]) -> None:
    if needle not in text:
        errors.append(f"{label}: missing {needle}")


def main() -> int:
    errors: list[str] = []
    toml_error = (tomllib.TOMLDecodeError,) if tomllib is not None else ()

    try:
        members = workspace_members()
    except (OSError, ValueError) + toml_error as error:
        errors.append(str(error))
        members = []

    exempt_members: set[str] = set()
    for raw_exempt in sorted(EXEMPT_WORKSPACE_MEMBERS):
        try:
            exempt_members.add(_normalize_member_path(raw_exempt))
        except ValueError as error:
            errors.append(f"EXEMPT_WORKSPACE_MEMBERS: {error}")

    if members:
        member_set = set(members)
        for exempt in sorted(exempt_members):
            if exempt not in member_set:
                errors.append(
                    f"EXEMPT_WORKSPACE_MEMBERS: {exempt} is not a workspace member in Cargo.toml"
                )
        if RELEASE_ANCHOR_MEMBER in exempt_members:
            errors.append(
                f"EXEMPT_WORKSPACE_MEMBERS: {RELEASE_ANCHOR_MEMBER} cannot be exempted"
            )
        if (ROOT / RELEASE_ANCHOR_MANIFEST).is_file():
            try:
                runtime_deps = runtime_dependency_members(RELEASE_ANCHOR_MEMBER)
            except (OSError, ValueError) + toml_error as error:
                errors.append(str(error))
                runtime_deps = set()
            for exempt in sorted(exempt_members & runtime_deps):
                errors.append(
                    f"EXEMPT_WORKSPACE_MEMBERS: {exempt} is a runtime dependency of "
                    f"{RELEASE_ANCHOR_MEMBER} and cannot be exempted"
                )

    checked_manifest_paths = [
        f"{member}/Cargo.toml" for member in members if member not in exempt_members
    ]

    cargo_packages: list[tuple[str, str, str]] = []
    for path in checked_manifest_paths:
        try:
            name, version = cargo_package(path)
        except (OSError, ValueError) + toml_error as error:
            errors.append(str(error))
            continue
        cargo_packages.append((path, name, version))

    tachi_server = next(
        (version for path, _, version in cargo_packages if path == RELEASE_ANCHOR_MANIFEST),
        "",
    )
    if not tachi_server:
        errors.append(f"{RELEASE_ANCHOR_MANIFEST}: missing release version")
    expected = tachi_server
    tag = f"v{expected}"

    for path, _, version in cargo_packages:
        require_match(path, version, expected, errors)

    cargo_names = [name for _, name, _ in cargo_packages]
    duplicate_names = sorted({name for name in cargo_names if cargo_names.count(name) > 1})
    if duplicate_names:
        errors.append(
            "Cargo manifests: duplicate package name(s): " + ", ".join(duplicate_names)
        )

    try:
        lock_versions = cargo_lock_versions(set(cargo_names))
    except (OSError, ValueError) as error:
        errors.append(str(error))
        lock_versions = {}
    for name in cargo_names:
        require_match(f"Cargo.lock {name}", lock_versions.get(name, ""), expected, errors)

    pinned_refs = [
        "README.md",
        "README.zh-CN.md",
        "README.classical.md",
        "scripts/install.sh",
        "docs/INSTALL.md",
    ]
    for path in pinned_refs:
        require_contains(path, read(path), f"/{tag}/scripts/install", errors)

    if errors:
        print("release version check failed:", file=sys.stderr)
        for error in errors:
            print(f"  - {error}", file=sys.stderr)
        return 1

    print(f"release version check passed: {expected}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
