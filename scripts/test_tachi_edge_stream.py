"""Exercise the embedded Linux program over local pipes with no SSH or Docker."""
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import tachi_edge_stream as edge
from tachi_edge_jobs import make_file_manifest, verify_file_result


SSH = r"""
import os, shlex, subprocess, sys
from pathlib import Path

root = Path(__file__).parent
python, isolated, command, program = shlex.split(sys.argv[-1])
assert (python, isolated, command) == ("python3", "-I", "-c")
assert "claim-12345678" not in program and str(root) not in program
program = program.replace("/tmp/tachi-edge-file-", str(root / "job-"))
result = subprocess.run([sys.executable, "-I", "-c", program], stdout=subprocess.PIPE)
if (root / "lost").exists() and result.returncode == 0:
    (root / "lost").unlink()
    sys.exit(255)
sys.stdout.buffer.write(result.stdout)
sys.exit(result.returncode)
"""

DOCKER = r"""
import gzip, hashlib, sys, time
from pathlib import Path

root = Path(__file__).parent
if sys.argv[1:3] == ["rm", "-f"]:
    with (root / "removed").open("a") as stream:
        stream.write(sys.argv[3] + "\n")
    sys.exit(0)
assert set(["--rm", "-i", "--pull=never", "--network=none", "--read-only", "--pids-limit=16",
            "--memory=64m", "--cpus=0.5", "--cap-drop=ALL", "--security-opt=no-new-privileges",
            "--user=65534:65534", "--entrypoint=/usr/bin/timeout"]) <= set(sys.argv)
assert any(a.startswith("--name=tachi-edge-file-") for a in sys.argv)
assert not any(a.startswith(("-v", "--mount", "--volume")) for a in sys.argv)
args = sys.argv[sys.argv.index("sha256:" + "a" * 64) + 1:]
assert args[:3] == ["-k", "1", "3600"]
with (root / "runs").open("a") as stream:
    stream.write("run\n")
deadline = time.monotonic() + 10
while (root / "hold").exists():
    assert time.monotonic() < deadline
    time.sleep(0.05)
if (root / "oversize").exists():
    # Emit past the output cap, then linger so the worker must kill CLI and rm container.
    try:
        sys.stdout.buffer.write(b"x" * 2048)
        sys.stdout.buffer.flush()
    except BrokenPipeError:
        pass
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        time.sleep(0.1)
    sys.exit(0)
if (root / "fail").exists():
    sys.stdout.buffer.write(b"discard")
    sys.exit(1)
data = sys.stdin.buffer.read()
if args[3:] == ["/usr/bin/gzip", "-n", "-c"]:
    sys.stdout.buffer.write(gzip.compress(data, mtime=0))
else:
    assert args[3:] == ["/usr/bin/sha256sum"]
    sys.stdout.buffer.write(hashlib.sha256(data).hexdigest().encode() + b"  -\n")
"""


@unittest.skipUnless(os.name == "posix", "requires POSIX process and directory primitives")
class StreamTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        for name, code in (("ssh", SSH), ("docker", DOCKER)):
            stub = self.root / name
            stub.write_text(f"#!{sys.executable} -I\n" + code)
            stub.chmod(0o700)
        env = patch.dict(os.environ, PATH=str(self.root))
        env.start()
        self.addCleanup(env.stop)
        self.source = self.root / "source"
        self.source.write_bytes(os.urandom(4 * edge.CHUNK + 47))
        self.out = self.root / "out"
        self.out.write_bytes(b"old")
        self.host = "stub"
        self.manifest = make_file_manifest(
            {"host": self.host, "node": "edge", "image": "sha256:" + "a" * 64},
            "gzip", self.source, "b" * 40, "claim-12345678-1234-1234-1234-123456789abc", "c" * 32,
        )
        self.job = self.root / ("job-" + self.manifest["job_id"])

    def test_detached_gzip_survives_lost_submit_and_ack(self):
        hold = self.root / "hold"
        lost = self.root / "lost"
        hold.touch()
        lost.touch()
        with self.assertRaises(RuntimeError):
            edge.submit_file(self.host, self.manifest, self.source)
        self.assertFalse(lost.exists())
        self.assertIsNone(edge.fetch_file(self.host, self.manifest, self.out))
        with self.assertRaises(RuntimeError):
            edge.fetch_file(self.host, dict(self.manifest, head="d" * 40), self.out)
        self.assertEqual(self.out.read_bytes(), b"old")
        with self.assertRaises(RuntimeError):
            edge.ack_file(self.host, self.manifest)
        with self.assertRaises(RuntimeError):
            edge.submit_file(self.host, self.manifest, self.source)
        hold.unlink()
        receipt = edge.fetch_file(self.host, self.manifest, self.out, 5)
        verify_file_result(self.manifest, self.source, receipt, self.out)
        self.assertEqual((self.root / "runs").read_text(), "run\n")
        self.assertFalse((self.job / "input").exists())
        with self.assertRaises(RuntimeError):
            edge.ack_file(self.host, dict(self.manifest, head="d" * 40))
        lost.touch()
        with self.assertRaises(RuntimeError):
            edge.ack_file(self.host, self.manifest)
        self.assertFalse(self.job.exists())
        edge.ack_file(self.host, self.manifest)

    def test_hash_and_corrupt_stream_never_replaces_destination(self):
        self.manifest["job"] = "hash-file"
        edge.submit_file(self.host, self.manifest, self.source)
        receipt = edge.fetch_file(self.host, self.manifest, self.out, 5)
        verify_file_result(self.manifest, self.source, receipt, self.out)
        self.out.write_bytes(b"old")
        (self.job / "output").write_bytes(b"x" * receipt["output_size"])
        with self.assertRaises(RuntimeError):
            edge.fetch_file(self.host, self.manifest, self.out)
        self.assertEqual(self.out.read_bytes(), b"old")
        with self.assertRaises(RuntimeError):
            edge.ack_file(self.host, self.manifest)
        self.assertTrue(self.job.exists())

    def test_changed_input_does_not_launch_docker(self):
        self.source.write_bytes(os.urandom(self.source.stat().st_size))
        with self.assertRaises(RuntimeError):
            edge.submit_file(self.host, self.manifest, self.source)
        self.assertFalse((self.root / "runs").exists())
        self.assert_failure()

    def test_worker_failure_drops_bulk_data(self):
        (self.root / "fail").touch()
        edge.submit_file(self.host, self.manifest, self.source)
        self.assert_failure()

    def test_interrupted_ack_is_idempotent_after_commit_and_empty_dir(self):
        self.manifest["job"] = "hash-file"
        edge.submit_file(self.host, self.manifest, self.source)
        receipt = edge.fetch_file(self.host, self.manifest, self.out, 5)
        verify_file_result(self.manifest, self.source, receipt, self.out)
        # Simulate crash after atomic `manifest -> acked` commit and partial unlink.
        (self.job / "manifest").replace(self.job / "acked")
        (self.job / "receipt").unlink()
        with self.assertRaises(RuntimeError):
            edge.ack_file(self.host, dict(self.manifest, head="d" * 40))
        self.assertTrue(self.job.exists())
        edge.ack_file(self.host, self.manifest)
        self.assertFalse(self.job.exists())
        # Simulate crash after final unlink and before rmdir.
        self.job.mkdir(mode=0o700)
        edge.ack_file(self.host, self.manifest)
        self.assertFalse(self.job.exists())

    def test_oversized_output_forces_container_removal(self):
        (self.root / "oversize").touch()
        small_program = edge._PROGRAM.replace(f"MAX_OUTPUT={edge.MAX_OUTPUT}", "MAX_OUTPUT=512")
        with patch.object(edge, "_PROGRAM", small_program):
            edge.submit_file(self.host, self.manifest, self.source)
            self.assert_failure()
        self.assertEqual(
            (self.root / "removed").read_text().splitlines(),
            ["tachi-edge-file-" + self.manifest["job_id"]],
        )

    def assert_failure(self):
        with self.assertRaises(edge.FileJobFailed):
            edge.fetch_file(self.host, self.manifest, self.out, 5)
        self.assertEqual(list(self.job.iterdir()), [self.job / "failed"])
        edge.ack_file(self.host, self.manifest)
        self.assertFalse(self.job.exists())


if __name__ == "__main__":
    unittest.main()
