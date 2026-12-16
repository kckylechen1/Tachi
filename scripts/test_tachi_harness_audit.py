"""End-to-end exercises of the single-file offline collector and comparator."""
import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest


CLI = [sys.executable, "-I", "-B", "-S", str(Path(__file__).with_name("tachi_harness_audit.py").resolve())]


def put(home, name, text):
    path = home / name
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")
    return path


def install(home, target, source, text, revision):
    content = put(home, f".agents/releases/{revision}/shared/{source}", text)
    link = home / target
    link.parent.mkdir(parents=True, exist_ok=True)
    link.symlink_to(content)
    return content


class OfflineAudit(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.a, self.b = self.root / "Studio", self.root / "Book with spaces"
        self.a.mkdir()
        self.b.mkdir()

    def invoke(self, *args, ok=True):
        result = subprocess.run(
            [*CLI, *args], capture_output=True, text=True, timeout=10, cwd=self.root,
            env=dict(os.environ, HOME=str(self.root / "unused"), TACHI_HOME=str(self.root / "no-db")),
        )
        self.assertEqual(result.returncode == 0, ok, (result.stdout, result.stderr))
        self.assertFalse((self.root / "no-db").exists())
        self.assertFalse((self.root / "unused").exists())
        return result

    def save(self, home, name):
        path = self.root / name
        self.invoke("snapshot", "--home", home, "--output", path)
        return path

    def test_two_homes_and_two_offline_artifacts_have_the_same_direction(self):
        for home, model, limit in [(self.a, "large", 6), (self.b, "small", 2)]:
            put(home, ".agents/constitution/core.md", "same rule")
            put(home, ".codex/config.toml", f'''model = "{model}"
[agents]
max_concurrent_threads_per_session = {limit}
[plugins."docs@provider"]
enabled = {str(home == self.a).lower()}
''')
            put(home, ".claude/settings.json", '{"enabledPlugins":{"shared":true}}')
        put(self.a, ".codex/agents/reviewer.toml", 'name = "reviewer"')
        put(self.b, ".claude/skills/local/SKILL.md", "book skill")
        put(self.a, ".gemini/config/mcp_config.json",
            '{"mcpServers":{"tachi":{"disabled":false,"url":"http://localhost"}}}')
        first = self.save(self.a, "ultra.json")
        second = self.save(self.b, "peer.json")
        live = self.invoke("compare", first, "--home", self.b, "--json")
        self.a.rename(self.root / "offline-a")
        self.b.rename(self.root / "offline-b")
        offline = self.invoke("compare", first, second, "--json", "--check", ok=False)
        self.assertEqual(json.loads(live.stdout), json.loads(offline.stdout))
        doc = json.loads(offline.stdout)
        self.assertEqual(doc["status"], "different")
        self.assertEqual(doc["missing"], ["antigravity/config/mcp/tachi", "codex/role/reviewer.toml"])
        self.assertEqual(doc["extra"], ["claude/skill/local"])
        self.assertEqual(doc["changed"], ["codex/config/model", "codex/config/plugin/docs@provider"])
        self.assertEqual(doc["local_differences"], ["codex/config/agents/max_concurrent_threads_per_session"])
        self.assertEqual(doc["equal"], 2)

    def test_different_release_same_content_and_same_release_edited_file(self):
        for home, pin in ((self.a, "1" * 40), (self.b, "2" * 40)):
            install(home, ".codex/AGENTS.md", "adapters/codex/AGENTS.md", "same", pin)
            tool = install(home, ".codex/bin/codex-explore", "bin/codex-explore", "helper", "3" * 40)
            tool.chmod(0o700)
            skill = put(home, f".agents/releases/{pin}/shared/adapters/claude/skills/dispatch/SKILL.md", "rule")
            (home / ".claude/skills").mkdir(parents=True)
            (home / ".claude/skills/dispatch").symlink_to(skill.parent)
        put(self.b, ".claude/skills/README.md", "not installed")
        put(self.b, ".claude/skills/archive/notes.md", "not installed either")
        first = self.save(self.a, "first.json")
        out = self.invoke("compare", first, "--home", self.b, "--check", "--json")
        doc = json.loads(out.stdout)
        self.assertEqual(doc["status"], "aligned")
        self.assertEqual(set(doc["release_differences"]), {"codex/rule/AGENTS.md", "claude/skill/dispatch"})
        tool.chmod(0o600)
        skill.write_text("not the same")
        out = self.invoke("compare", first, "--home", self.b, "--check", "--json", ok=False)
        self.assertEqual(json.loads(out.stdout)["changed"], ["claude/skill/dispatch", "codex/tool/codex-explore"])

    def test_managed_local_layers_do_not_mask_hand_edits(self):
        for home in (self.a, self.b):
            local = f"machine {home.name}"
            put(home, ".tachi/machine.local.md", local)
            body = (f"@{home}/.agents/constitution/core.md\n\nHome = {home}\n\n"
                    f"<!-- tachi:machine-local:start -->\n{local}\n<!-- tachi:machine-local:end -->\n")
            fingerprint = hashlib.sha256(body.encode()).hexdigest()
            stamp = (f"<!-- tachi:instruction-sync v1 id=rules revision=test source_sha256={'0' * 64} "
                     f"body_sha256={fingerprint} -->\n")
            target = put(home, ".claude/CLAUDE.md", body + stamp)
        first = self.save(self.a, "first.json")
        result = self.invoke("compare", first, "--home", self.b, "--json", "--check")
        self.assertEqual(json.loads(result.stdout)["local_differences"], ["tachi/machine"])
        target.write_text("Untracked edit\n" + body + stamp)
        result = self.invoke("compare", first, "--home", self.b, "--json", "--check", ok=False)
        doc = json.loads(result.stdout)
        self.assertEqual(doc["issues"]["peer"], {"claude/rule/CLAUDE.md": "local_edit"})
        self.assertEqual(doc["status"], "incomplete")
        self.assertFalse(doc["missing"])

    def test_no_paths_commands_secrets_or_account_values_cross_the_boundary(self):
        for home in (self.a, self.b):
            private = "PRIVATE-SENTINEL-" + home.name
            put(home, ".codex/config.toml", f'''
model = "retained-only-as-a-hash"
[mcp_servers.tachi]
url = "https://example.invalid/{private}"
http_headers_helper = "{private}"
[mcp_servers.tachi.env]
MARKER = "{private}"
[projects."{home}"]
trust_level = "{private}"
[[skills.config]]
path = "{home}/.codex/plugins/cache/{private}/skills/sheets/SKILL.md"
enabled = false
''')
            put(home, ".claude.json", json.dumps({
                "oauthAccount": {"email": private}, "projects": {str(home): {}},
                "mcpServers": {"context7": {"command": private, "args": [private]}},
            }))
            put(home, ".config/opencode/opencode.json", json.dumps({
                "mcp": {"servers": {"tachi": {"headers": {"Authorization": private}, "url": private}}},
                "agents": {"reader": {"model": "same", "permissions": private}},
            }))
            os.mkfifo(home / ".codex/auth.json")
            put(home, ".codex/agents/old.toml.bak", private)
            put(home, ".zcode/v2/credentials.json", private)
            snap = self.save(home, home.name + ".json")
            text = snap.read_text()
            for leaked in ("PRIVATE-SENTINEL", "retained-only-as-a-hash", str(home), "Authorization", "old.toml"):
                self.assertNotIn(leaked, text)
            self.assertEqual(stat.S_IMODE(snap.stat().st_mode), 0o600)
        a = self.root / (self.a.name + ".json")
        self.invoke("compare", a, snap, "--check")
        put(self.b, ".claude.json", '{"mcpServers":{"context7":{"command":"same","disabled":true}}}')
        result = self.invoke("compare", a, "--home", self.b, "--json")
        self.assertEqual(json.loads(result.stdout)["changed"], ["claude/user/mcp/context7"])

    def test_problems_are_never_reported_as_a_match_or_a_missing_mcp(self):
        put(self.a, ".codex/config.toml", '[mcp_servers.tachi]\ncommand = "x"')
        first = self.save(self.a, "one.json")
        put(self.b, ".codex/config.toml", 'invalid "RAW-CONFIG"')
        (self.b / ".codex/AGENTS.md").symlink_to(put(self.root, "foreign", "NOT A RULE"))
        (self.b / ".codex/agents").symlink_to(self.root / "gone")
        (self.b / ".gemini/skills").mkdir(parents=True)
        (self.b / ".gemini/skills/old").symlink_to(self.root / "gone")
        os.mkfifo(self.b / ".codex/skills")
        put(self.b, ".claude/settings.json", '{"model":"a","model":"b"}')
        result = self.invoke("compare", first, "--home", self.b, "--json", "--check", ok=False)
        self.assertNotIn("RAW-CONFIG", result.stderr + result.stdout)
        report = json.loads(result.stdout)
        self.assertEqual(report["status"], "incomplete")
        self.assertEqual(report["issues"]["peer"], {
            "claude/config": "invalid", "codex/config": "invalid", "codex/rule/AGENTS.md": "unsafe_link",
            "codex/role": "broken_link", "codex/skill": "unreadable",
            "gemini/skill/old": "broken_link",
        })
        self.assertEqual(report["missing"], [])

    def test_gemini_http_and_sse_and_opencode_command_vectors(self):
        for home, key in ((self.a, "httpUrl"), (self.b, "url")):
            put(home, ".gemini/settings.json", json.dumps({
                "mcpServers": {"tachi": {key: "http://localhost/mcp"}},
            }))
            put(home, ".config/opencode/opencode.json", json.dumps({
                "mcp": {"servers": {"tools": {"type": "local", "command": ["run", home.name]}}},
            }))
        first = self.save(self.a, "a.json")
        result = self.invoke("compare", first, "--home", self.b, "--json")
        report = json.loads(result.stdout)
        self.assertEqual(report["changed"], ["gemini/config/mcp/tachi"])
        self.assertEqual(report["equal"], 1)
        put(self.b, ".gemini/settings.json", '{"mcpServers":{"tachi":{}}}')
        put(self.b, ".codex/config.toml", "[mcp_servers.tachi]\ncommand = []")
        result = self.invoke("compare", first, "--home", self.b, "--json", "--check", ok=False)
        report = json.loads(result.stdout)
        self.assertEqual(report["status"], "incomplete")
        self.assertEqual(report["issues"]["peer"], {"gemini/config": "invalid", "codex/config": "invalid"})
        self.assertFalse(report["missing"])

    def test_mistyped_limits_cannot_pass_as_local_differences(self):
        for home in (self.a, self.b):
            put(home, ".codex/config.toml", 'model = "same"')
            put(home, ".claude/CLAUDE.md", "shared")
        first = self.save(self.a, "a.json")
        for limit in ['"wrong"', "true"]:
            put(self.b, ".codex/config.toml", f'model = "same"\nmodel_context_window = {limit}')
            result = self.invoke("compare", first, "--home", self.b, "--json", "--check", ok=False)
            report = json.loads(result.stdout)
            self.assertEqual(report["status"], "incomplete")
            self.assertEqual(report["issues"]["peer"], {"codex/config": "invalid"})
            self.assertFalse(report["local_differences"])

    def test_missing_child_of_foreign_directory_is_unverified(self):
        put(self.a, ".codex/skills/review/SKILL.md", "installed")
        foreign = self.root / "other"
        foreign.mkdir()
        (self.b / ".codex/skills").mkdir(parents=True)
        (self.b / ".codex/skills/review").symlink_to(foreign)
        first = self.save(self.a, "a.json")
        result = self.invoke("compare", first, "--home", self.b, "--json", "--check", ok=False)
        report = json.loads(result.stdout)
        self.assertEqual(report["issues"]["peer"], {"codex/skill/review": "unsafe_link"})
        self.assertFalse(report["missing"])

    def test_normalize_bare_home_without_folding_a_neighbour_directory(self):
        for home in (self.a, self.b):
            put(home, ".codex/AGENTS.md", f"Root {home}\nSee {home}/docs\n")
            put(home, ".claude/CLAUDE.md", f"Other {home}-archive/docs\n")
        first = self.save(self.a, "a.json")
        result = self.invoke("compare", first, "--home", self.b, "--json")
        report = json.loads(result.stdout)
        self.assertEqual(report["changed"], ["claude/rule/CLAUDE.md"])
        self.assertEqual(report["equal"], 1)

    def test_untrusted_reports_and_output_collisions(self):
        base = self.save(self.a, "-reference")
        peer = self.save(self.b, "-book")
        self.invoke("compare", "--check", "--", base.name, peer.name, ok=False)
        original = base.read_bytes()
        self.invoke("snapshot", "--home", self.a, "--output", base, ok=False)
        link = self.root / "out"
        link.symlink_to(base)
        self.invoke("snapshot", "--home", self.a, "--output", link, ok=False)
        self.assertEqual(base.read_bytes(), original)
        initial = json.loads(original)
        for content in (
            b'{"schema_version":1,"schema_version":2}',
            json.dumps(dict(initial, schema_version="unknown")).encode(),
            json.dumps(dict(initial, shared={"codex/config/model": "RAW-INPUT"})).encode(),
            json.dumps(dict(initial, issues={"role/\x1b[2J": "invalid"})).encode(),
        ):
            peer.write_bytes(content)
            error = self.invoke("compare", "--", base.name, peer.name, ok=False)
            self.assertFalse(error.stdout)
            self.assertNotIn("RAW-INPUT", error.stderr)
            self.assertNotIn("Traceback", error.stderr)


if __name__ == "__main__":
    unittest.main()
