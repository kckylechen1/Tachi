"""Offline registry and capability discovery checks, using local SSH and Docker stubs."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
from tachi_edge_jobs import JOBS, load_node


IMAGE = "sha256:" + "a" * 64
MISSING = "sha256:" + "b" * 64

SSH = """
import json, shlex, subprocess, sys
from pathlib import Path
root = Path(__file__).parent
with (root / "contacts").open("a") as log:
    print(sys.argv[-2], file=log)
assert "-oStrictHostKeyChecking=yes" in sys.argv
python, isolated, command, program = shlex.split(sys.argv[-1])
assert (python, isolated, command) == ("python3", "-I", "-c")
request = sys.stdin.buffer.read()
assert json.loads(request) == ["sha256:" + c * 64 for c in "ab"]
assert "sha256:" not in program
if sys.argv[-2] == "offline":
    sys.exit(255)
if sys.argv[-2] == "unexpected":
    print(json.dumps(dict(architecture="x86_64", cpu_count=4, memory_bytes=123,
                          installed_images=["sha256:" + "c" * 64])))
    sys.exit()
sys.exit(subprocess.run([sys.executable, "-I", "-c", program], input=request).returncode)
"""

DOCKER = """
import sys
assert sys.argv[1:-1] == ["image", "inspect", "--format", "{{.Id}}"]
print("sha256:" + "a" * 64)
"""


class NodeTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.registry = self.root / "registry"
        self.source = self.root / "input.json"
        self.contacts = self.root / "contacts"
        for name, program in (("ssh", SSH), ("docker", DOCKER)):
            path = self.root / name
            path.write_text(f"#!{sys.executable}\n" + program)
            path.chmod(0o700)
        self.profile = dict(schema="tachi.edge.node.v1", node="alpha", host="local-stub",
                            enabled=True, role="verifier",
                            jobs={job: MISSING if job == "c-check" else IMAGE for job in JOBS})
        self.source.write_text(json.dumps(self.profile))
        self.source.chmod(0o600)

    def cli(self, action, *args, code=0):
        result = subprocess.run(
            [sys.executable, Path(__file__).with_name("tachi_edge_nodes.py"), action,
             "--registry", self.registry, *args],
            capture_output=True, text=True, env=dict(os.environ, PATH=str(self.root)),
        )
        self.assertEqual(result.returncode, code, result.stderr)
        if not code:
            return json.loads(result.stdout)

    def test_registered_copy_is_private_and_revocable(self):
        record = self.cli("register", "--node", self.source)
        path = Path(record["path"])
        self.assertEqual(path, self.registry.resolve() / "alpha.json")
        self.assertEqual(path.stat().st_mode & 0o777, 0o600)
        self.assertEqual(load_node(path, "sha256")["host"], "local-stub")
        self.source.write_text(json.dumps(dict(self.profile, host="other")))
        self.cli("register", "--node", self.source, code=2)
        self.assertEqual(self.cli("list"), [dict(record, online=None)])
        self.cli("disable", "--name", "../input", code=2)
        self.cli("disable", "--name", "alpha")
        self.cli("register", "--node", self.source, code=2)
        for job in JOBS:
            with self.assertRaises(ValueError):
                load_node(path, job)
        self.assertEqual(self.cli("list", "--probe"), [dict(record, enabled=False, online=None)])
        self.assertFalse(self.contacts.exists())

    def test_probe_only_credits_registered_pins(self):
        for name in ("offline", "unexpected", "local-stub"):
            self.source.write_text(json.dumps(dict(self.profile, node=name, host=name)))
            self.cli("register", "--node", self.source)
        online, offline, unexpected = self.cli("list", "--probe")
        self.assertTrue(online["online"])
        self.assertGreater(online["cpu_count"], 0)
        self.assertGreater(online["memory_bytes"], 0)
        self.assertTrue(online["architecture"])
        self.assertEqual(online["installed_images"], [IMAGE])
        self.assertEqual(online["available_jobs"], sorted(set(JOBS) - {"c-check"}))
        for node in (offline, unexpected):
            self.assertFalse(node["online"])
            self.assertEqual(node["available_jobs"], [])
        self.assertEqual(self.contacts.read_text().splitlines(), ["local-stub", "offline", "unexpected"])

    def test_invalid_profiles_and_unsafe_paths_are_rejected_before_contact(self):
        for changes in (dict(node="../outside"), dict(host="-v"), dict(enabled=False),
                        dict(jobs={"sha256": IMAGE, "c-check": "latest"})):
            self.source.write_text(json.dumps(dict(self.profile, **changes)))
            self.cli("register", "--node", self.source, code=2)
        self.assertFalse((self.root / "outside.json").exists())
        self.source.write_text(json.dumps(self.profile))
        self.registry.chmod(0o755)
        self.cli("register", "--node", self.source, code=2)
        self.registry.chmod(0o700)
        (self.registry / "alpha.json").symlink_to(self.source)
        self.cli("list", "--probe", code=2)
        self.cli("disable", "--name", "alpha", code=2)
        self.assertFalse(self.contacts.exists())


if __name__ == "__main__":
    unittest.main()
