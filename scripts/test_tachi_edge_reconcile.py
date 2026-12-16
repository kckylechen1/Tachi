"""Offline controller reconciliation with synthetic state and no Hub or worker."""
import base64
import datetime as dt
from contextlib import ExitStack, redirect_stderr, redirect_stdout
import fcntl
import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import tachi_edge as edge
from dogfood_e2e import make_fixture_repo
from tachi_edge_jobs import make_file_manifest


class ReconciliationTests(unittest.TestCase):
    def setUp(self):
        stack = ExitStack()
        self.addCleanup(stack.close)
        stack.enter_context(patch.dict(os.environ))
        for name in ("Daemon", "submit", "submit_file", "fetch", "fetch_file",
                     "acknowledge", "ack_file", "transition", "call", "Project.connect"):
            stack.enter_context(patch("tachi_edge." + name, side_effect=AssertionError(name)))
        self.root = Path(stack.enter_context(tempfile.TemporaryDirectory())).resolve()
        self.repo = make_fixture_repo(self.root)
        self.source = self.repo / "README.md"
        self.snapshot = self.root / "input.bin"
        self.snapshot.write_bytes(self.source.read_bytes())
        self.output = self.root / "output.bin"
        self.lock = self.root / "lock"
        self.lock.touch()
        self.node = self.root / "node.json"
        self.grant = dict(host="private-host", node="alpha", image="sha256:" + "a" * 64)
        self.profile = dict(schema="tachi.edge.node.v1", node="alpha", host=self.grant["host"],
                            enabled=True, role="verifier",
                            jobs={k: self.grant["image"] for k in ("hash-file", "sort-lines")})
        self.node.write_text(json.dumps(self.profile))
        head = subprocess.check_output(["git", "-C", self.repo, "rev-parse", "HEAD"], text=True).strip()
        self.ids = (head, "claim-12345678-1234-1234-1234-123456789abc", "c" * 32)
        self.state = dict(phase="submitted", lease="2099-01-01T00:00:00Z", version=1,
                          manifest=make_file_manifest(self.grant, "hash-file", self.snapshot, *self.ids))
        self.journal = self.root / "state.json"
        self.mode = ["--tachi", sys.executable]
        self.hub = "http://127.0.0.1:1234/mcp"
        self.project = ["--project-root", str(self.repo), "--hub", self.hub]
        self.binding = dict(root=str(self.repo), hub=self.hub, project="local",
                            database=str(self.repo / ".tachi/tachi-memory.db"), global_path="/local/store")
        self.expect = self.root / "expected.json"

    def offline(self, args, code, expect):
        def files():
            return {p.name: (p.stat().st_mtime_ns, p.read_bytes()) for p in self.root.iterdir() if p.is_file()}

        before = files()
        argv = ["edge", *args, "--node", str(self.node)]
        if expect:
            argv.extend(["--expect", str(self.expect)])
        out = io.StringIO()
        with patch.object(sys, "argv", argv), redirect_stdout(out), redirect_stderr(io.StringIO()):
            self.assertEqual(edge.main(), code)
        self.assertEqual(files(), before)
        for private in (str(self.root), "private-host", "dogfood fixture"):
            self.assertNotIn(private, out.getvalue())
        return out.getvalue()

    def prepare(self, job, source, *, expect=False, code=0):
        args = [*self.project, "--prepare", "--job", job, "--input", str(source)]
        raw = self.offline(args, code, expect)
        if code:
            self.assertEqual(raw, "")
            return
        self.assertTrue(raw.endswith("\n"))
        self.assertEqual(raw.count("\n"), 1)
        self.assertLessEqual(len(raw.encode("utf-8")), 4096)
        data = source.read_bytes()
        self.assertEqual(json.loads(raw), dict(
            schema="tachi.edge.declaration.v1", job=job, node="alpha", image=self.grant["image"],
            head=self.ids[0], input=source.relative_to(self.repo).as_posix(),
            input_sha256=hashlib.sha256(data).hexdigest(), byte_size=len(data)))
        return raw

    def inspect(self, code=0, *, expect=False):
        if self.state is not None:
            self.journal.write_text(json.dumps(self.state))
        args = [*self.mode, "--state", str(self.root), "--reconcile"]
        report = json.loads(self.offline(args, code, expect))
        if expect and not code:
            self.assertEqual(report["expectation"], "matched")
        else:
            self.assertNotIn("expectation", report)
        self.assertEqual((report["remote"], report["hub"]), ("unknown", "unchecked"))
        if code:
            self.assertEqual((report["local"], report["next_step"]), ("unverified", "manual_reconciliation"))
        return report

    def test_project_declaration_binds_path_even_for_identical_files(self):
        self.mode = self.project
        self.state.update(project=self.binding, input="README.md", lease="2000-01-01T00:00:00Z")
        other = self.repo / "copy.md"
        other.write_bytes(self.source.read_bytes())
        self.expect.write_text(self.prepare("hash-file", other))
        self.prepare("hash-file", self.source, expect=True, code=2)
        self.inspect(2, expect=True)

        self.expect.write_text(self.prepare("hash-file", self.source))
        self.prepare("hash-file", self.source, expect=True)
        original = self.inspect()
        self.assertEqual(original["next_step"], "manual_reconciliation")
        self.assertEqual(self.inspect(expect=True), dict(original, expectation="matched"))
        self.snapshot.write_bytes(b"corrupt")
        self.inspect(2, expect=True)

    def test_prepare_enforces_job_limits_and_strict_declaration(self):
        self.source.write_bytes(b"x" * edge.MAX_BYTES + b"\n")
        self.prepare("hash-file", self.source)
        self.prepare("sort-lines", self.source, code=2)
        self.source.write_bytes(b"x")
        raw = self.prepare("hash-file", self.source)
        valid = json.loads(raw)
        for case, document in {
            "duplicate": '{"node":"alpha",' + raw.lstrip()[1:],
            "extra": json.dumps(dict(valid, host="private-host")),
            "boolean equals one": json.dumps(dict(valid, byte_size=True)),
            "float equals one": json.dumps(dict(valid, byte_size=1.0)),
            "oversized": raw.ljust(4097),
        }.items():
            with self.subTest(case=case):
                self.expect.write_text(document)
                self.prepare("hash-file", self.source, expect=True, code=2)

    def test_expected_input_can_still_have_a_rejected_result(self):
        self.mode = self.project
        self.profile["jobs"]["c-check"] = self.grant["image"]
        self.node.write_text(json.dumps(self.profile))
        data = b"int broken(\n"
        self.source.write_bytes(data)
        self.snapshot.write_bytes(data)
        self.expect.write_text(self.prepare("c-check", self.source))
        manifest = edge.make_manifest(self.grant, "c-check", data, *self.ids)
        self.state.update(phase="terminal", version=3, project=self.binding, input="README.md",
                          manifest=manifest, status="rejected", eval_id="eval-3")
        self.output.write_bytes(b"")
        (self.root / "receipt.json").write_text(json.dumps(dict(
            manifest=manifest, exit_code=1, output_size=0, output_b64="",
            output_sha256=hashlib.sha256(b"").hexdigest())))
        report = self.inspect(expect=True)
        self.assertEqual((report["result"]["status"], report["next_step"]), ("rejected", "resume_ack"))

    def test_declaration_modes_are_offline_and_project_only(self):
        job = ["--job", "hash-file", "--input", str(self.source)]
        state = ["--state", str(self.root)]
        prepare = [*self.project, "--prepare", *job]
        for args in ([*self.mode, "--prepare", *job], [*prepare, *state], [*prepare, "--park"],
                     [*prepare, "--resume"], [*prepare, "--reconcile"],
                     [*self.project, *state, *job], [*self.project, *state, "--resume"],
                     [*self.mode, *state, "--reconcile"]):
            with self.subTest(args=args):
                with self.assertRaises(SystemExit) as error:
                    self.offline(args, 2, expect="--prepare" not in args)
                self.assertEqual(error.exception.code, 2)

    def test_parked_transfer_loss_and_renewal_budget(self):
        self.assertEqual(self.inspect()["next_step"], "resume_original")
        self.output.write_bytes(b"unconfirmed")
        self.state.update(renewals=2, version=3)
        report = self.inspect()
        self.assertEqual((report["evidence"], report["version"]), ("output_only", 3))
        self.state.update(renewals=edge.MAX_RENEWALS, version=edge.MAX_RENEWALS + 1)
        self.assertEqual(self.inspect()["next_step"], "manual_reconciliation")
        self.state.update(renewals=0, version=1, lease="2000-01-01T00:00:00Z")
        report = self.inspect()
        self.assertTrue(report["lease_expired"])
        self.assertEqual(report["next_step"], "manual_reconciliation")
        with self.assertRaisesRegex(RuntimeError, "stale Edge claim"):
            edge.run(Path(sys.executable), self.root, self.node, resume=True)

    def test_node_expiry_stops_resume_and_ack_even_with_a_live_claim_lease(self):
        profile = dict(self.profile, schema="tachi.edge.node.v2", expires_at="2099-01-01T00:00:00Z")
        expired = dict(profile, expires_at="2000-01-01T00:00:00Z")
        self.node.write_text(json.dumps(expired))
        self.inspect(2)
        with self.assertRaisesRegex(ValueError, "expired"):
            edge.run(Path(sys.executable), self.root, self.node, resume=True)

        manifest = self.state["manifest"]
        data = (manifest["input_sha256"] + "  -\n").encode()
        self.output.write_bytes(data)
        receipt = dict(manifest=manifest, exit_code=0, output_size=len(data),
                       output_sha256=hashlib.sha256(data).hexdigest())
        (self.root / "receipt.json").write_text(json.dumps(receipt))
        self.state.update(phase="terminal", version=3, status="verified", eval_id="eval-2")
        self.node.write_text(json.dumps(profile))
        self.assertEqual(self.inspect()["next_step"], "resume_ack")
        check_result = edge.check_result

        def expire(*args):
            result = check_result(*args)
            self.node.write_text(json.dumps(expired))
            return result

        with patch.object(edge, "check_result", side_effect=expire), self.assertRaisesRegex(ValueError, "expired"):
            edge.run(Path(sys.executable), self.root, self.node, resume=True)
        self.assertEqual(json.loads(self.journal.read_bytes()), self.state)

    def test_last_file_renewal_must_leave_a_fetch_attempt(self):
        self.state.update(renewals=59, version=60)
        for seconds, step in ((599, "manual_reconciliation"), (600, "manual_reconciliation"),
                              (601, "resume_original")):
            with self.subTest(seconds=seconds), patch.object(edge, "lease_remaining",
                                                            return_value=dt.timedelta(seconds=seconds)):
                report = self.inspect()
                self.assertFalse(report["lease_expired"])
                self.assertEqual(report["next_step"], step)
        self.state.update(renewals=58, version=59)
        with patch.object(edge, "lease_remaining", return_value=dt.timedelta(seconds=600)):
            self.assertEqual(self.inspect()["next_step"], "resume_original")

    def test_unconfirmed_completion_and_lost_ack(self):
        manifest = self.state["manifest"]
        output = (manifest["input_sha256"] + "  -\n").encode()
        self.state.update(phase="completing", version=2)
        self.inspect(2)
        self.output.write_bytes(output)
        report = self.inspect()
        self.assertEqual((report["evidence"], report["next_step"]), ("output_only", "manual_reconciliation"))
        receipt = dict(manifest=manifest, exit_code=0, output_size=len(output),
                       output_sha256=hashlib.sha256(output).hexdigest())
        (self.root / "receipt.json").write_text(json.dumps(receipt))
        report = self.inspect()
        self.assertEqual(report["result"]["output_sha256"], receipt["output_sha256"])
        self.assertEqual(report["next_step"], "manual_reconciliation")
        self.state.update(phase="terminal", version=3, status="verified", eval_id="eval-1",
                          lease="2000-01-01T00:00:00Z")
        self.assertEqual(self.inspect()["next_step"], "resume_ack")
        self.state.update(phase="acked")
        self.assertEqual(self.inspect()["next_step"], "none")
        self.output.write_bytes(b"corrupt")
        self.inspect(2)

    def test_inline_project_binding_and_receipt(self):
        self.mode = self.project.copy()
        self.expect.write_text(self.prepare("sort-lines", self.source))
        data = self.source.read_bytes()
        self.state = None
        self.root = self.root / "parked"
        self.journal = self.root / "state.json"
        args = dict(tachi=None, root=self.root, node=self.node, project_root=self.repo, hub=self.hub)

        def complete(worker, tool, action, **params):
            self.assertEqual((tool, action), ("tachi_task", "complete"))
            return dict(recorded=True, task_id=params["task_id"], outcome=params["outcome"],
                        evidence_refs=params["evidence_refs"],
                        eval_entry=dict(id="eval-2", read_target=dict(scope="project", project="local")))

        transitions = [dict(claim_id=self.ids[1]), dict(transition_version=1, lease_expires_at="2099-01-01T00:00:00Z"),
                       dict(transition_version=2, lease_expires_at="2099-01-01T00:00:00Z"), dict(transition_version=3)]
        with ExitStack() as stack:
            stack.enter_context(redirect_stdout(io.StringIO()))
            stack.enter_context(patch.object(edge.Project, "connect"))
            stack.enter_context(patch.object(edge.Project, "binding", return_value=self.binding))
            stack.enter_context(patch.object(edge, "transition", side_effect=transitions))
            submit = stack.enter_context(patch.object(edge, "submit", side_effect=RuntimeError("disconnect")))
            with self.assertRaisesRegex(RuntimeError, "disconnect"):
                edge.run(**args, job="sort-lines", source=self.source, park=True)
            manifest = submit.call_args.args[1]
            self.assertEqual(self.inspect()["job_id"], manifest["job_id"])
            receipt = dict(manifest=manifest, exit_code=0, output_size=len(data),
                           output_sha256=hashlib.sha256(data).hexdigest(),
                           output_b64=base64.b64encode(data).decode())
            fetch = stack.enter_context(patch.object(edge, "fetch", return_value=receipt))
            stack.enter_context(patch.object(edge, "call", side_effect=complete))
            ack = stack.enter_context(patch.object(edge, "acknowledge"))
            self.assertEqual(edge.run(**args, resume=True), 0)
            submit.assert_called_once()
            fetch.assert_called_once_with(self.grant["host"], manifest)
            ack.assert_called_once_with(self.grant["host"], manifest)
        self.assertEqual(self.inspect()["evidence"], "receipt_and_output_verified")
        self.assertEqual(self.inspect(expect=True)["next_step"], "none")
        self.mode[-1] = "http://127.0.0.1:1235/mcp"
        self.inspect(2)
        self.mode[-1] = self.hub
        self.source.write_bytes(b"changed")
        self.inspect(2)

    def test_busy_missing_or_inconsistent_state(self):
        with self.lock.open() as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.inspect(2)
        self.lock.unlink()
        self.inspect(2)
        self.lock.touch()
        for changes in (dict(version=True), dict(phase="unknown"), dict(lease="bad"),
                        dict(manifest=dict(self.state["manifest"], head="0" * 40))):
            with patch.dict(self.state, changes):
                self.inspect(2)
        self.node.write_text(json.dumps(dict(self.profile, enabled=False)))
        self.inspect(2)
        self.node.write_text(json.dumps(self.profile))
        self.snapshot.write_bytes(b"changed")
        self.inspect(2)

    def test_advisory_failure_still_persists_terminal_state_for_resume_ack(self):
        manifest = self.state["manifest"]
        output = (manifest["input_sha256"] + "  -\n").encode()
        receipt = dict(manifest=manifest, exit_code=0, output_size=len(output),
                       output_sha256=hashlib.sha256(output).hexdigest())
        self.journal.write_text(json.dumps(self.state))

        def fake_fetch(_host, _manifest, output_path, wait_seconds=60):
            output_path.write_bytes(output)
            return receipt

        def fake_complete(_worker, tool, action, **params):
            self.assertEqual((tool, action), ("tachi_task", "complete"))
            return dict(recorded=True, task_id=params["task_id"], outcome=params["outcome"],
                        evidence_refs=params["evidence_refs"], eval_entry=dict(id="eval-9"))

        class DummyDaemon:
            def __init__(self, *_args, **_kwargs):
                self.port = 1234
                self.env = {}
                self.url = "http://127.0.0.1:1234/mcp"

            def start(self):
                pass

            def stop(self):
                pass

        transitions = [
            dict(transition_version=2, lease_expires_at="2099-01-01T00:00:00Z"),
            dict(transition_version=3),
        ]
        with ExitStack() as stack:
            stack.enter_context(redirect_stdout(io.StringIO()))
            stack.enter_context(patch.object(edge, "Daemon", DummyDaemon))
            stack.enter_context(patch.object(edge, "McpSession", return_value=object()))
            stack.enter_context(patch.object(edge, "fetch_file", side_effect=fake_fetch))
            stack.enter_context(patch.object(edge, "transition", side_effect=transitions))
            stack.enter_context(patch.object(edge, "call", side_effect=fake_complete))
            stack.enter_context(patch.object(edge, "advisory", side_effect=RuntimeError("observer down")))
            with self.assertRaisesRegex(RuntimeError, "observer down"):
                edge.run(Path(sys.executable), self.root, self.node, resume=True)

        persisted = json.loads(self.journal.read_bytes())
        self.assertEqual((persisted["phase"], persisted["status"], persisted["version"], persisted["eval_id"]),
                         ("terminal", "verified", 3, "eval-9"))
        self.state = None
        report = self.inspect()
        self.assertEqual(report["next_step"], "resume_ack")


if __name__ == "__main__":
    unittest.main()
