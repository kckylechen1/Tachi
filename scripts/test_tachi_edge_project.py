"""Project dispatch must leave one claim and evaluation in the selected Hub."""
from contextlib import redirect_stdout
import datetime as dt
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
from dogfood_e2e import Daemon, McpSession, find_key, free_port, make_fixture_repo
from tachi_edge_project import Project
from test_tachi_edge import DOCKER, SSH


@unittest.skipUnless(os.name == "posix", "Edge requires POSIX")
class ProjectTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.repo = make_fixture_repo(self.root)
        self.source = self.repo / "README.md"

    def test_checkout_boundary(self):
        project = Project(self.repo, "http://127.0.0.1:1234/mcp")
        outside = self.root / "outside"
        outside.write_bytes(b"local")
        alias = self.repo / "alias"
        alias.symlink_to(outside)
        for path in (alias, outside, self.repo / ".git" / "HEAD"):
            with self.subTest(path=path), self.assertRaises(ValueError):
                project.resolve_input(path)
        with self.assertRaises(ValueError):
            Project(self.repo, "http://127.0.0.1:1234@other/mcp")

    def test_checkout_alias_uses_git_spelling(self):
        alias = self.repo.parent / self.repo.name.upper()
        if not alias.is_dir():
            alias.symlink_to(self.repo, target_is_directory=True)
        project = Project(alias, "http://127.0.0.1:1234/mcp")
        self.assertEqual(project.root, self.repo)
        self.assertEqual(project.resolve_input(alias / self.source.name), self.source.name)

    def test_hub_cannot_rebind_checkout(self):
        project = Project(self.repo, "http://127.0.0.1:1234/mcp")
        binding = dict(session_project="a", effective_named_project="a", global_path="/home/a",
                       resolved_named_path=str(self.repo / ".tachi/tachi-memory.db"))
        with patch("tachi_edge_project.McpSession") as client:
            client.return_value.call.return_value = True, {"binding": binding}, ""
            project.connect("edge-test")
            for changed in (dict(global_path="/other"), dict(resolved_named_path="/other"),
                            dict(session_project="b", effective_named_project="b")):
                client.return_value.call.return_value = True, {"binding": dict(binding, **changed)}, ""
                with self.assertRaises(RuntimeError):
                    project.connect("edge-test")

    def declared_job(self):
        import tachi_edge

        node = self.root / "node.json"
        node.write_text(json.dumps(dict(schema="tachi.edge.node.v1", node="test", host="local-stub",
                                        enabled=True, role="verifier", jobs={"hash-file": "sha256:" + "a"*64})))
        args = dict(tachi=None, project_root=self.repo, hub="http://127.0.0.1:1234/mcp",
                    node=node, job="hash-file", source=self.source)
        expected = self.root / "expected.json"
        with patch.dict(os.environ), redirect_stdout(io.StringIO()) as out:
            tachi_edge.run(**args, root=None, prepare=True)
        expected.write_text(out.getvalue())
        return dict(args, root=self.root / "state", require_declaration=expected)

    def test_declared_input_path_must_match_before_creating_state_or_contacting_hub(self):
        import tachi_edge

        args = self.declared_job()
        other = self.repo / "same-content.bin"
        other.write_bytes(self.source.read_bytes())
        with patch.dict(os.environ), patch.object(Project, "connect", side_effect=AssertionError):
            with self.assertRaises(ValueError):
                tachi_edge.run(**dict(args, source=other))
            self.assertFalse(args["root"].exists())

    def test_binding_cannot_switch_the_checked_revision_or_local_ssh_alias(self):
        import tachi_edge

        def drift(identity):
            if change == "head":
                subprocess.run(["git", "-C", self.repo, "-c", "user.name=test", "-c", "user.email=test@invalid",
                                "commit", "-qm", "Advance HEAD", "--allow-empty"], check=True)
            else:
                node = args["node"]
                node.write_text(json.dumps(dict(json.loads(node.read_bytes()), host="other-host")))
            return object()

        for change in ("head", "host"):
            with self.subTest(change=change), patch.dict(os.environ):
                args = dict(self.declared_job(), root=self.root / change)
                with patch.object(Project, "connect", side_effect=drift) as connect, \
                        patch.object(Project, "binding", return_value={}), \
                        patch.object(tachi_edge, "transition", side_effect=AssertionError):
                    with self.assertRaises((ValueError, RuntimeError)):
                        tachi_edge.run(**args)
                    connect.assert_called_once()
                    self.assertFalse((args["root"] / "state.json").exists())

    def test_unpinned_job_stops_if_profile_expires_while_claiming(self):
        import tachi_edge

        args = self.declared_job()
        args.pop("require_declaration")
        node = args["node"]
        grant = dict(json.loads(node.read_bytes()), schema="tachi.edge.node.v2", expires_at="2099-01-01T00:00:00Z")
        node.write_text(json.dumps(grant))

        def claim(worker, action, *params, **kwargs):
            self.assertEqual(action, "claim")
            node.write_text(json.dumps(dict(grant, expires_at="2000-01-01T00:00:00Z")))
            return {"claim_id": "claim-12345678-1234-1234-1234-123456789abc"}

        with patch.dict(os.environ), patch.object(Project, "connect"), \
                patch.object(Project, "binding", return_value={}), \
                patch.object(tachi_edge, "transition", side_effect=claim) as transition, \
                patch.object(tachi_edge, "submit_file", side_effect=AssertionError):
            with self.assertRaisesRegex(ValueError, "expired"):
                tachi_edge.run(**args)
            transition.assert_called_once()
            self.assertFalse((args["root"] / "state.json").exists())

    def test_snapshot_changed_during_heartbeat_cannot_replace_declared_input(self):
        import tachi_edge

        args = self.declared_job()
        expected = json.loads(args["require_declaration"].read_bytes())
        claim = "claim-12345678-1234-1234-1234-123456789abc"

        def heartbeat(worker, action, *params, **kwargs):
            if action == "claim":
                self.assertEqual(kwargs["expected_head"], expected["head"])
                return {"claim_id": claim}
            self.assertEqual((action, params), ("heartbeat", (claim, 0)))
            (args["root"] / "input.bin").write_bytes(b"different input")
            return {"lease_expires_at": "2099-01-01T00:00:00Z"}

        with patch.dict(os.environ), patch.object(Project, "connect"), \
                patch.object(Project, "binding", return_value={}), \
                patch.object(tachi_edge, "transition", side_effect=heartbeat) as transition, \
                patch.object(tachi_edge, "submit_file", side_effect=AssertionError):
            with self.assertRaises((RuntimeError, ValueError)):
                tachi_edge.run(**args, park=True)
            self.assertEqual(transition.call_count, 2)
            self.assertFalse((args["root"] / "state.json").exists())

    @unittest.skipUnless(os.environ.get("TACHI_EDGE_TEST_BINARY"), "requires local Tachi binary")
    def test_existing_hub_owns_evaluation_and_rejects_changed_input(self):
        daemon = Daemon(Path(os.environ["TACHI_EDGE_TEST_BINARY"]), self.root, free_port())
        self.addCleanup(daemon.stop)
        daemon.start()
        for name, program in (("ssh", SSH), ("docker", DOCKER)):
            stub = self.root / name
            stub.write_text(f"#!{sys.executable} -I\n" + program)
            stub.chmod(0o700)
        node = self.root / "node.json"
        node.write_text(json.dumps(dict(schema="tachi.edge.node.v1", node="test", host="local-stub",
                                        enabled=True, role="verifier", jobs={"sort-lines": "sha256:" + "a"*64})))
        state = self.root / "state"
        cli = Path(__file__).with_name("tachi_edge.py").resolve()

        def invoke(code, *args, repo=self.repo):
            state_args = [] if "--prepare" in args else ["--state", state]
            result = subprocess.run(
                [sys.executable, "-B", cli, "--project-root", repo, "--hub", daemon.url,
                 "--node", node, *state_args, *args],
                timeout=50, capture_output=True, text=True, cwd=self.root,
                env={"HOME": str(self.root), "PATH": f"{self.root}:/usr/bin:/bin"})
            self.assertEqual(result.returncode, code, result.stdout + result.stderr)
            return result.stdout

        self.source.write_bytes(b"z\na\n")
        job = ["--job", "sort-lines", "--input", self.source]
        expected = self.root / "expected.json"
        expected.write_text(invoke(0, "--prepare", *job))
        self.assertFalse(state.exists())
        self.source.write_bytes(b"z\nb\n")
        invoke(2, *job, "--park", "--require-declaration", expected)
        self.assertFalse(state.exists())
        self.assertFalse((self.root / "connections").exists())
        self.source.write_bytes(b"z\na\n")
        invoke(0, *job, "--park", "--require-declaration", expected)
        journal = state / "state.json"
        pending = json.loads(journal.read_bytes())
        invoke(2, "--resume", "--require-declaration", expected)
        other = self.root / "other"
        other.mkdir()
        other_repo = make_fixture_repo(other)
        subprocess.run(["git", "-C", other_repo, "remote", "set-url", "origin",
                        "https://example.invalid/other/other.git"], check=True)
        (other_repo / "README.md").write_bytes(self.source.read_bytes())
        other_project = Project(other_repo, daemon.url)
        other_project.connect("edge-test")
        other_key = other_project.binding()["project"]
        self.assertNotEqual(pending["project"]["project"], other_key)
        # An explicit project on complete must win over an eval domain route.
        daemon.stop()
        (daemon.app_home / "routing.json").write_text(json.dumps(
            {"domain_routes": [{"project": other_key, "domains": ["eval"]}]}))
        daemon.start()
        invoke(2, "--resume", repo=other_repo)
        self.source.write_bytes(b"changed\n")
        invoke(2, "--resume")
        self.assertEqual(json.loads(journal.read_bytes()), pending)
        self.assertEqual((self.root / "connections").read_text(), "ssh\n")
        self.source.write_bytes(b"z\na\n")
        invoke(0, "--resume")
        invoke(0, "--resume")
        final = json.loads(journal.read_bytes())
        self.assertEqual((final["phase"], final["manifest"]), ("acked", pending["manifest"]))
        self.assertEqual((self.root / "runs").read_text(), "run\n")
        self.assertEqual((state / "output.bin").read_bytes(), b"a\nz\n")
        report = json.loads(invoke(0, "--reconcile", "--expect", expected))
        self.assertEqual((report["expectation"], report["recorded_eval_id"]), ("matched", final["eval_id"]))
        self.assertEqual(report["result"]["status"], "verified")
        bound = Project(self.repo, daemon.url).connect("edge-test")
        get = dict(action="get", id=final["eval_id"], format="json")
        ok, got, _ = bound.call("tachi_memory", **get)
        self.assertTrue(ok)
        self.assertEqual(find_key(got, "id"), final["eval_id"])
        ok, absent, _ = other_project.connect("edge-test").call("tachi_memory", **get)
        self.assertTrue(ok)
        self.assertIs(find_key(absent, "found"), False)
        ok, absent, _ = McpSession(daemon.url).call("tachi_memory", **get)
        self.assertTrue(ok)
        self.assertIs(find_key(absent, "found"), False)

    @unittest.skipUnless(os.environ.get("TACHI_EDGE_TEST_BINARY"), "requires local Tachi binary")
    def test_wait_renews_original_claim_and_resumes_after_transfer_loss(self):
        import tachi_edge
        from test_tachi_edge_stream import DOCKER as file_docker, SSH as file_ssh

        daemon = Daemon(Path(os.environ["TACHI_EDGE_TEST_BINARY"]), self.root, free_port())
        self.addCleanup(daemon.stop)
        daemon.start()
        for name, code in (("ssh", file_ssh), ("docker", file_docker)):
            stub = self.root / name
            stub.write_text(f"#!{sys.executable} -I\n" + code)
            stub.chmod(0o700)
        node = self.root / "node.json"
        node.write_text(json.dumps(dict(schema="tachi.edge.node.v1", node="test", host="local-stub",
                                        enabled=True, role="verifier", jobs={"gzip": "sha256:" + "a"*64})))
        state = self.root / "state"
        args = dict(tachi=None, root=state, node=node, project_root=self.repo, hub=daemon.url)
        self.source.write_bytes(os.urandom(100000))
        journal = state / "state.json"
        with patch.dict(os.environ, PATH=f"{self.root}:/usr/bin:/bin"):
            tachi_edge.run(**args, source=self.source, job="gzip", park=True)
            original = json.loads(journal.read_bytes())
            # Simulate a slow upload or a controller returning late in the lease.
            short = dt.datetime.now(dt.timezone.utc) + dt.timedelta(seconds=150)
            journal.write_text(json.dumps(dict(original, lease=short.strftime("%Y-%m-%dT%H:%M:%SZ"))))

            def pending(*args, **kwargs):
                if json.loads(journal.read_bytes())["version"] == 1:
                    self.fail("download started without reserving enough time")
                if json.loads(journal.read_bytes())["version"] == 2:
                    return None
                raise RuntimeError("lost transfer")

            with patch.object(tachi_edge, "fetch_file", side_effect=pending):
                with self.assertRaisesRegex(RuntimeError, "lost transfer"):
                    tachi_edge.run(**args, resume=True)
            renewed = json.loads(journal.read_bytes())
            self.assertEqual((renewed["renewals"], renewed["version"]), (2, 3))
            self.assertEqual(renewed["manifest"], original["manifest"])
            self.assertEqual(tachi_edge.run(**args, resume=True), 0)
            final = json.loads(journal.read_bytes())
            self.assertEqual((final["phase"], final["version"]), ("acked", 5))
            self.assertEqual(final["manifest"], original["manifest"])
            self.assertEqual((self.root / "runs").read_text(), "run\n")


if __name__ == "__main__":
    unittest.main()
