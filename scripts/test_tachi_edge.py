"""Run the embedded Edge worker locally without external hosts or a Docker daemon."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import dogfood_edge_transport as transport
from tachi_edge_jobs import make_manifest, verify_result


# Redirect the worker's absolute scratch root before executing its actual program.
SSH = r"""
import os, shlex, signal, subprocess, sys
from pathlib import Path

root = Path(__file__).parent
with (root / "connections").open("a") as log:
    log.write("ssh\n")
python, isolated, command, program = shlex.split(sys.argv[-1])
assert (python, isolated, command) == ("python3", "-I", "-c")
assert "/tmp/tachi-edge-" in program
program = program.replace("/tmp/tachi-edge-", str(root / "tachi-edge-"))
result = subprocess.run([sys.executable, "-I", "-c", program], capture_output=True)
lost = root / "drop-response"
if lost.exists() and result.returncode == 0:
    target = lost.read_text()
    lost.unlink()
    if target:
        pid = int(target)
        if pid <= 1 or pid != os.getppid() or result.stdout != b"ok\n":
            sys.exit(1)
        os.kill(pid, signal.SIGKILL)
    sys.exit(255)
sys.stdout.buffer.write(result.stdout)
sys.exit(result.returncode)
"""

DOCKER = r"""
import sys
from pathlib import Path

with Path(__file__).with_name("runs").open("a") as runs:
    runs.write("run\n")
assert "--entrypoint=/usr/bin/sort" in sys.argv
assert "--network=none" in sys.argv and "--pull=never" in sys.argv
sys.stdout.buffer.writelines(sorted(sys.stdin.buffer))
"""


@unittest.skipUnless(os.name == "posix", "Edge worker requires POSIX directory operations")
class EdgeIntegrationTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        for name, source in (("ssh", SSH), ("docker", DOCKER)):
            stub = self.root / name
            stub.write_text(f"#!{sys.executable} -I\n" + source)
            stub.chmod(0o700)
        env = patch.dict(os.environ, PATH=str(self.root))
        env.start()
        self.addCleanup(env.stop)

    def test_lost_submit_response_recovers_once_and_only_matching_ack_cleans_up(self):
        host = "local-stub"
        payload = b"z\na\na\n"
        manifest = make_manifest(
            {"node": "test", "host": host, "image": "sha256:" + "a" * 64},
            "sort-lines", payload, "b" * 40, "claim-12345678-1234-1234-1234-123456789abc",
            "c" * 32,
        )
        lost = self.root / "drop-response"
        lost.touch()
        with self.assertRaises(RuntimeError):
            transport.submit(host, manifest, payload)
        self.assertFalse(lost.exists(), "worker did not finish successfully before disconnect")

        conflict = dict(manifest, head="d" * 40)
        for request in (manifest, conflict):
            with self.assertRaises(RuntimeError):
                transport.submit(host, request, payload)
        receipt = transport.fetch(host, manifest)
        self.assertEqual(verify_result(manifest, payload, receipt), b"a\na\nz\n")
        for operation in (transport.fetch, transport.acknowledge):
            with self.assertRaises(RuntimeError):
                operation(host, conflict)
        self.assertEqual(transport.fetch(host, manifest), receipt)
        self.assertEqual((self.root / "runs").read_text(), "run\n")

        transport.acknowledge(host, manifest)
        self.assertFalse((self.root / ("tachi-edge-" + manifest["job_id"])).exists())
        transport.acknowledge(host, manifest)

        # Simulate crash after unlinking receipt.json and before rmdir: empty dir
        # is cleaned idempotently, whereas a dir with `pending` is still rejected.
        scratch_dir = self.root / ("tachi-edge-" + manifest["job_id"])
        scratch_dir.mkdir(mode=0o700)
        (scratch_dir / "pending").write_text("in-flight")
        with self.assertRaises(RuntimeError):
            transport.acknowledge(host, manifest)
        self.assertTrue(scratch_dir.exists())
        (scratch_dir / "pending").unlink()
        transport.acknowledge(host, manifest)
        self.assertFalse(scratch_dir.exists())

    @unittest.skipUnless(os.environ.get("TACHI_EDGE_TEST_BINARY"), "requires local Tachi binary")
    def test_hub_resume_after_cli_killed_before_submit_response(self):
        state = self.root / "state"
        node = self.root / "node.json"
        profile = dict(schema="tachi.edge.node.v1", node="test", host="local-stub",
                       enabled=True, role="verifier", jobs={"sort-lines": "sha256:" + "a" * 64})
        node.write_text(json.dumps(profile))
        node.chmod(0o600)
        source = self.root / "input"
        source.write_bytes(b"z\na\n")

        def cli(expected_code, *args):
            with subprocess.Popen(
                [sys.executable, "-B", str(Path(__file__).resolve().with_name("tachi_edge.py")),
                 "--tachi", os.environ["TACHI_EDGE_TEST_BINARY"], "--state", state, "--node", node, *args],
                cwd=self.root, env={"HOME": str(self.root), "PATH": f"{self.root}:/usr/bin:/bin"},
                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
            ) as process:
                if expected_code == -signal.SIGKILL:
                    lost.write_text(str(process.pid))
                try:
                    output, _ = process.communicate(timeout=60)
                except subprocess.TimeoutExpired:
                    process.kill()
                    raise
                self.assertEqual(process.returncode, expected_code, output)

        lost = self.root / "drop-response"
        cli(-signal.SIGKILL, "--job", "sort-lines", "--input", source)
        self.assertFalse(lost.exists())
        journal = state / "state.json"
        pending = json.loads(journal.read_bytes())
        self.assertEqual(pending["phase"], "submitted")
        source.unlink()
        node.write_text(json.dumps(dict(profile, enabled=False)))
        cli(2, "--resume")
        self.assertEqual(json.loads(journal.read_bytes()), pending)
        self.assertEqual((self.root / "connections").read_text(), "ssh\n")

        node.write_text(json.dumps(profile))
        cli(0, "--resume")
        final = json.loads(journal.read_bytes())
        self.assertEqual(final["manifest"], pending["manifest"])
        self.assertEqual((final["phase"], final["status"], final["version"]), ("acked", "verified", 3))
        self.assertTrue(final["eval_id"])
        self.assertEqual((state / "output.bin").read_bytes(), b"a\nz\n")
        self.assertFalse((self.root / ("tachi-edge-" + final["manifest"]["job_id"])).exists())
        cli(0, "--resume")
        self.assertEqual(json.loads(journal.read_bytes()), final)
        self.assertEqual((self.root / "runs").read_text(), "run\n")


if __name__ == "__main__":
    unittest.main()
