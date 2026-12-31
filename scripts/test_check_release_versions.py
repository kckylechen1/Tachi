"""Regression tests for the release-version inventory checker."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import tempfile
import unittest
from pathlib import Path


SCRIPT = Path(__file__).with_name("check_release_versions.py")
SPEC = importlib.util.spec_from_file_location("check_release_versions", SCRIPT)
assert SPEC and SPEC.loader
checker = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(checker)


VERSION = "1.9.0"
DEFAULT_RUNTIME_MEMBERS = (
    "crates/memcore",
    "crates/tachi-server",
    "crates/tachi-llm",
    "crates/tachi-runtime-core",
    "tools/cleaner",
)
DEFAULT_EXEMPT_MEMBERS = (
    "crates/tachi-contract-tests",
    "crates/tachi-vault-tests",
)


@contextlib.contextmanager
def parser_mode(use_tomllib: bool):
    previous = checker.tomllib
    if not use_tomllib:
        checker.tomllib = None
    try:
        yield
    finally:
        checker.tomllib = previous


@contextlib.contextmanager
def release_fixture(
    *,
    runtime_members: tuple[str, ...] = DEFAULT_RUNTIME_MEMBERS,
    exempt_members: tuple[str, ...] = DEFAULT_EXEMPT_MEMBERS,
    configured_exemptions: frozenset[str] | None = None,
    rename_manifest: str | None = None,
    lock_version: str = VERSION,
    version_overrides: dict[str, str] | None = None,
    server_dependencies: str | None = None,
    member_dependencies: dict[str, str] | None = None,
):
    version_overrides = version_overrides or {}
    member_dependencies = member_dependencies or {}
    all_members = list(runtime_members) + [
        m for m in exempt_members if m not in runtime_members
    ]
    exempt_set = (
        frozenset(exempt_members)
        if configured_exemptions is None
        else configured_exemptions
    )

    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        members_toml = ",\n".join(f'    "{member}"' for member in all_members)
        (root / "Cargo.toml").write_text(
            f"[workspace]\n# Workspace members\nmembers = [\n{members_toml},\n]\n",
            encoding="utf-8",
        )

        package_names: list[tuple[str, str]] = []
        for member in all_members:
            manifest_rel = f"{member}/Cargo.toml"
            name = Path(member).name
            if member == "tools/cleaner":
                name = "tachi-clean"
            if manifest_rel == rename_manifest:
                name = "renamed-release-crate"
            default_ver = "0.1.0" if member in exempt_members else VERSION
            ver = version_overrides.get(member, default_ver)
            package_names.append((name, ver if member in exempt_members else lock_version))

            deps_block = ""
            if member == "crates/tachi-server":
                if server_dependencies is not None:
                    deps_block = "\n" + server_dependencies
                else:
                    deps_block = (
                        '\n[dependencies]\n'
                        'memcore = { path = "../memcore" }\n'
                        'tachi-llm = { path = "../tachi-llm" }\n'
                        'tachi-clean = { path = "../../tools/cleaner" }\n'
                    )
            elif member in member_dependencies:
                deps_block = "\n" + member_dependencies[member]

            manifest = root / manifest_rel
            manifest.parent.mkdir(parents=True, exist_ok=True)
            manifest.write_text(
                f'[package]\nname = "{name}"\nversion = "{ver}"\n{deps_block}',
                encoding="utf-8",
            )

        (root / "Cargo.lock").write_text(
            "\n".join(
                f'[[package]]\nname = "{name}"\nversion = "{ver}"\n'
                for name, ver in package_names
            ),
            encoding="utf-8",
        )
        for path in [
            "README.md",
            "README.zh-CN.md",
            "README.classical.md",
            "scripts/install.sh",
            "docs/INSTALL.md",
        ]:
            target = root / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(f"/{'v' + VERSION}/scripts/install\n", encoding="utf-8")

        previous_root = checker.ROOT
        previous_exempt = checker.EXEMPT_WORKSPACE_MEMBERS
        checker.ROOT = root
        checker.EXEMPT_WORKSPACE_MEMBERS = exempt_set
        try:
            yield root
        finally:
            checker.ROOT = previous_root
            checker.EXEMPT_WORKSPACE_MEMBERS = previous_exempt


class ReleaseVersionInventoryTests(unittest.TestCase):
    def test_no_hardcoded_rust_manifest_paths_constant(self) -> None:
        self.assertFalse(hasattr(checker, "RUST_MANIFEST_PATHS"))

    def test_lock_package_names_follow_the_manifest_inventory(self) -> None:
        with release_fixture(rename_manifest="crates/tachi-llm/Cargo.toml"):
            self.assertEqual(checker.main(), 0)

    def test_lock_version_mismatch_stays_loud(self) -> None:
        stderr = io.StringIO()
        with release_fixture(lock_version="9.9.9"), contextlib.redirect_stderr(stderr):
            self.assertEqual(checker.main(), 1)
        self.assertIn(
            "Cargo.lock memcore: expected 1.9.0, got 9.9.9",
            stderr.getvalue(),
        )

    def test_duplicate_or_missing_cargo_names_fail_loudly(self) -> None:
        cases = (
            (
                '[package]\nname = "memcore"\nversion = "1.9.0"\n',
                "Cargo manifests: duplicate package name(s): memcore",
            ),
            (
                '[package]\nversion = "1.9.0"\n',
                "crates/tachi-server/Cargo.toml: missing package.name",
            ),
        )
        for manifest_body, expected_error in cases:
            with self.subTest(expected_error=expected_error), release_fixture() as root:
                (root / "crates/tachi-server/Cargo.toml").write_text(
                    manifest_body, encoding="utf-8"
                )
                stderr = io.StringIO()
                with contextlib.redirect_stderr(stderr):
                    self.assertEqual(checker.main(), 1)
                self.assertIn(expected_error, stderr.getvalue())

    def test_toml_comments_single_quotes_and_multiline_strings(self) -> None:
        inline_comment = '[package] # release package\nname = "memcore"\nversion = "1.9.0"\n'
        found, fields = checker._parse_toml_package_fields(inline_comment)
        self.assertTrue(found)
        self.assertEqual((fields.get("name"), fields.get("version")), ("memcore", "1.9.0"))

        single_quotes = "[package]\nname = 'memcore'\nversion = '1.9.0'\n"
        found, fields = checker._parse_toml_package_fields(single_quotes)
        self.assertTrue(found)
        self.assertEqual((fields.get("name"), fields.get("version")), ("memcore", "1.9.0"))

        multiline_literal = (
            '[package]\nname = "memcore"\nversion = "9.9.9"\n'
            "description = '''\nversion = \"1.9.0\"\n'''\n"
        )
        found, fields = checker._parse_toml_package_fields(multiline_literal)
        self.assertTrue(found)
        self.assertEqual((fields.get("name"), fields.get("version")), ("memcore", "9.9.9"))

        multiline_basic = (
            '[package]\nname = "memcore"\nversion = "9.9.9"\n'
            'description = """\nversion = "1.9.0"\n"""\n'
        )
        found, fields = checker._parse_toml_package_fields(multiline_basic)
        self.assertTrue(found)
        self.assertEqual((fields.get("name"), fields.get("version")), ("memcore", "9.9.9"))

        comment_quote = (
            '[package]\nname = "memcore"\nkeywords = [ # "unclosed in comment\n    "database",\n]\nversion = "2.0.0"\n'
        )
        found, fields = checker._parse_toml_package_fields(comment_quote)
        self.assertTrue(found)
        self.assertEqual((fields.get("name"), fields.get("version")), ("memcore", "2.0.0"))

        comment_apostrophe = (
            "[package]\nname = \"memcore\"\nkeywords = [ # don't reorder\n    \"database\",\n]\nversion = \"2.0.0\"\n"
        )
        found, fields = checker._parse_toml_package_fields(comment_apostrophe)
        self.assertTrue(found)
        self.assertEqual((fields.get("name"), fields.get("version")), ("memcore", "2.0.0"))

        escaped_multiline_delim = (
            '[package]\nname = "memcore"\ndescription = """Example: \\""" [example]\ntext\n"""\nversion = "2.0.0"\n'
        )
        found, fields = checker._parse_toml_package_fields(escaped_multiline_delim)
        self.assertTrue(found)
        self.assertEqual((fields.get("name"), fields.get("version")), ("memcore", "2.0.0"))

        escaped_multiline_mismatch = (
            '[package]\nname = "memcore"\nversion = "9.9.9"\ndescription = """Example: \\""" version = "2.0.0"\n"""\n'
        )
        found, fields = checker._parse_toml_package_fields(escaped_multiline_mismatch)
        self.assertTrue(found)
        self.assertEqual((fields.get("name"), fields.get("version")), ("memcore", "9.9.9"))

    def test_fallback_decodes_quoted_keys_and_unicode_without_weakening_mismatch(self):
        with parser_mode(False):
            for header in ['["package"]', "['package']", r'["pack\u0061ge"]']:
                with self.subTest(header=header), release_fixture() as root:
                    manifest = root / "crates/memcore/Cargo.toml"
                    manifest.write_text(
                        header + '\n"name" = "memcore"\n"version" = "\\u0031.9.0"\n',
                        encoding="utf-8",
                    )
                    self.assertEqual(checker.main(), 0)
                    manifest.write_text(
                        header + '\nname = "memcore"\nversion = "\\U00000039.9.9"\n',
                        encoding="utf-8",
                    )
                    with contextlib.redirect_stderr(io.StringIO()):
                        self.assertEqual(checker.main(), 1)
            for body in [
                '[package]\nname="memcore"\nversion="\\uD800"\n',
                '[package]\nname="memcore"\nversion="\\q"\n',
                '[package]\nname="memcore"\nversion="1.9.0"\nversion="9.9.9"\n',
                '[package]\nname="memcore"\nversion="1.9.0',
            ]:
                with self.subTest(body=body):
                    with self.assertRaises(ValueError):
                        checker._parse_toml_package_fields(body)

    def test_lock_ignores_same_named_external_packages_in_both_orders(self):
        external = '\n[[package]]\nname = "memcore"\nversion = "9.9.9"\nsource = "registry+https://example.invalid"\n'
        for first in [True, False]:
            with self.subTest(first=first), release_fixture() as root:
                lock = root / "Cargo.lock"
                original = lock.read_text(encoding="utf-8")
                lock.write_text(
                    external + original if first else original + external,
                    encoding="utf-8",
                )
                self.assertEqual(checker.main(), 0)
            with release_fixture(lock_version="9.9.9") as root:
                lock = root / "Cargo.lock"
                lock.write_text(
                    lock.read_text(encoding="utf-8") + external.replace("9.9.9", VERSION),
                    encoding="utf-8",
                )
                with contextlib.redirect_stderr(io.StringIO()):
                    self.assertEqual(checker.main(), 1)

    def test_dynamic_member_discovery_and_new_member_drift_both_parsers(self) -> None:
        for use_tomllib in (True, False):
            with self.subTest(use_tomllib=use_tomllib), parser_mode(use_tomllib):
                # New aligned member discovered automatically from Cargo.toml passes.
                with release_fixture(
                    runtime_members=DEFAULT_RUNTIME_MEMBERS + ("crates/tachi-new-crate",)
                ):
                    self.assertEqual(checker.main(), 0)

                # New drifted member fails loudly without needing any static list update.
                stderr = io.StringIO()
                with release_fixture(
                    runtime_members=DEFAULT_RUNTIME_MEMBERS + ("crates/tachi-new-crate",),
                    version_overrides={"crates/tachi-new-crate": "0.1.0"},
                ), contextlib.redirect_stderr(stderr):
                    self.assertEqual(checker.main(), 1)
                self.assertIn(
                    "crates/tachi-new-crate/Cargo.toml: expected 1.9.0, got 0.1.0",
                    stderr.getvalue(),
                )

    def test_stale_exemption_fails_under_both_parsers(self) -> None:
        for use_tomllib in (True, False):
            with self.subTest(use_tomllib=use_tomllib), parser_mode(use_tomllib):
                stderr = io.StringIO()
                with release_fixture(
                    configured_exemptions=frozenset(
                        DEFAULT_EXEMPT_MEMBERS + ("crates/tachi-removed-tests",)
                    )
                ), contextlib.redirect_stderr(stderr):
                    self.assertEqual(checker.main(), 1)
                self.assertIn(
                    "EXEMPT_WORKSPACE_MEMBERS: crates/tachi-removed-tests is not a workspace member in Cargo.toml",
                    stderr.getvalue(),
                )

    def test_exempting_runtime_dependency_or_anchor_fails_under_both_parsers(self) -> None:
        for use_tomllib in (True, False):
            with self.subTest(use_tomllib=use_tomllib), parser_mode(use_tomllib):
                # Direct runtime dependency of tachi-server cannot be exempted.
                stderr = io.StringIO()
                with release_fixture(
                    configured_exemptions=frozenset(
                        DEFAULT_EXEMPT_MEMBERS + ("tools/cleaner",)
                    )
                ), contextlib.redirect_stderr(stderr):
                    self.assertEqual(checker.main(), 1)
                self.assertIn(
                    "EXEMPT_WORKSPACE_MEMBERS: tools/cleaner is a runtime dependency of crates/tachi-server",
                    stderr.getvalue(),
                )

                # Transitive runtime dependency (tachi-server -> tools/cleaner -> crates/tachi-runtime-core).
                stderr = io.StringIO()
                with release_fixture(
                    configured_exemptions=frozenset(
                        DEFAULT_EXEMPT_MEMBERS + ("crates/tachi-runtime-core",)
                    ),
                    member_dependencies={
                        "tools/cleaner": (
                            '[dependencies.tachi-runtime-core]\n'
                            'path = "../../crates/tachi-runtime-core"\n'
                        )
                    },
                ), contextlib.redirect_stderr(stderr):
                    self.assertEqual(checker.main(), 1)
                self.assertIn(
                    "EXEMPT_WORKSPACE_MEMBERS: crates/tachi-runtime-core is a runtime dependency of crates/tachi-server",
                    stderr.getvalue(),
                )

                # Target-specific runtime dependency cannot be exempted.
                stderr = io.StringIO()
                with release_fixture(
                    configured_exemptions=frozenset(
                        DEFAULT_EXEMPT_MEMBERS + ("crates/tachi-runtime-core",)
                    ),
                    server_dependencies=(
                        '[dependencies]\n'
                        'memcore = { path = "../memcore" }\n'
                        "[target.'cfg(unix)'.dependencies]\n"
                        'tachi-runtime-core = { path = "../tachi-runtime-core" }\n'
                    ),
                ), contextlib.redirect_stderr(stderr):
                    self.assertEqual(checker.main(), 1)
                self.assertIn(
                    "EXEMPT_WORKSPACE_MEMBERS: crates/tachi-runtime-core is a runtime dependency of crates/tachi-server",
                    stderr.getvalue(),
                )

                # crates/tachi-server itself cannot be exempted.
                stderr = io.StringIO()
                with release_fixture(
                    configured_exemptions=frozenset(
                        DEFAULT_EXEMPT_MEMBERS + ("crates/tachi-server",)
                    )
                ), contextlib.redirect_stderr(stderr):
                    self.assertEqual(checker.main(), 1)
                self.assertIn(
                    "EXEMPT_WORKSPACE_MEMBERS: crates/tachi-server cannot be exempted",
                    stderr.getvalue(),
                )

                # dev-dependencies do NOT block exemption.
                with release_fixture(
                    server_dependencies=(
                        '[dependencies]\n'
                        'memcore = { path = "../memcore" }\n'
                        '[dev-dependencies]\n'
                        'tachi-contract-tests = { path = "../tachi-contract-tests" }\n'
                    ),
                ):
                    self.assertEqual(checker.main(), 0)

    def test_fallback_workspace_members_handles_comments_quotes_and_errors(self) -> None:
        workspace_toml = (
            "[workspace] # root\n"
            "members = [\n"
            '    # comment with "quotes" and [brackets]\n'
            "    'crates/memcore',\n"
            '    "crates/tachi-server", # inline comment\n'
            "]\n"
            "[workspace.dependencies]\n"
            'serde = "1"\n'
        )
        self.assertEqual(
            checker._parse_toml_workspace_members(workspace_toml),
            ["crates/memcore", "crates/tachi-server"],
        )

        for invalid in [
            "[package]\nname = 'foo'\n",
            "[workspace]\nresolver = '2'\n",
            "[workspace]\nmembers = [\n    'crates/memcore'\n",
            "[workspace]\nmembers = ['crates/a']\n[workspace]\nmembers = ['crates/b']\n",
        ]:
            with self.subTest(invalid=invalid):
                with self.assertRaises(ValueError):
                    checker._parse_toml_workspace_members(invalid)


if __name__ == "__main__":
    unittest.main()
