"""Regression checks for the dogfood release-comparison exit status."""
import contextlib
import io
import json
import os
import shlex
import socket
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import dogfood_e2e as dogfood


@unittest.skipUnless(os.name == "posix", "native peer fixtures use POSIX file replacement")
class NativeTurnTests(unittest.TestCase):
    def test_open_turn_reader_keeps_its_snapshot_when_the_peer_publishes(self):
        for peer, method, field in (("native_codex_app_server.py", "turn/start", "input"),
                                    ("native_acp_worker.py", "session/prompt", "prompt")):
            with self.subTest(peer=peer), tempfile.TemporaryDirectory() as home:
                turn = Path(home) / "turn.json"
                previous = {"turn": 1, "prompt": "previous message"}
                turn.write_text(json.dumps(previous))
                # Both peers exit at [crash] just after publishing, before requesting permission.
                prompt = "[crash] next message"
                request = {"id": 1, "method": method, "params": {field: [{"text": prompt}]}}
                with turn.open() as reader:
                    result = subprocess.run(
                        [sys.executable, Path(__file__).parent / "fixtures" / peer],
                        input=json.dumps(request) + "\n", capture_output=True, text=True,
                        env={**os.environ, "HOME": home}, cwd=home, timeout=10,
                    )
                    self.assertEqual(result.returncode, 17, result.stderr)
                    self.assertEqual(json.load(reader), previous)
                self.assertEqual(json.loads(turn.read_text())["prompt"], prompt)


class McpSessionTests(unittest.TestCase):
    warning = "⚠️ stuck-detection: tool 'tachi_memory' has been called 3 times with identical arguments within 60s."

    def call(self, *texts, error=False):
        result = {"content": [{"type": "text", "text": text} for text in texts], "isError": error}
        with patch.object(dogfood.McpSession, "_post", return_value=({"result": result}, {})):
            return dogfood.McpSession("unused").call("tachi_memory", action="search")

    def initialize_failure(self, response):
        session = dogfood.McpSession.__new__(dogfood.McpSession)
        with patch.object(session, "_post", return_value=(response, {"Mcp-Session-Id": "private-id"})) as post:
            with self.assertRaises(RuntimeError) as raised:
                session.__init__("unused")
            post.assert_called_once()
            self.assertEqual(post.call_args.args[0]["method"], "initialize")
            self.assertIsNone(session.session_id)
            return str(raised.exception)

    def test_initialize_rejection_reports_only_code_and_local_hint(self):
        for binding, hint in (
            ("project", "set X-Tachi-Project to a registered project name"),
            ("X-Tachi-Workspace-Root", "set X-Tachi-Workspace-Root to an absolute path visible to the daemon"),
            ("other", "request rejected"),
        ):
            with self.subTest(binding=binding):
                error = {"code": -32602, "data": "private-data",
                         "message": f"invalid HTTP direct-connect {binding} binding: /private/path"}
                self.assertEqual(self.initialize_failure({"error": error}),
                                 f"MCP initialize failed (-32602): {hint}")

    def test_initialize_rejects_invalid_response_even_with_session_header(self):
        for response in (None, {"result": []}, {"result": {}, "error": {"code": "private-code"}}):
            with self.subTest(response=response):
                message = self.initialize_failure(response)
                self.assertIn("MCP initialize failed", message)
                self.assertNotIn("private", message)

    def test_stuck_warning_preserves_payload_and_raw_text(self):
        body = '{"recall_status":"partial"}'
        self.assertEqual(self.call(body, self.warning),
                         (True, {"recall_status": "partial"}, body + self.warning))

    def test_unexpected_content_is_not_discarded(self):
        for texts in (("{}", "unexpected"), ("{}", "unexpected", self.warning),
                      ("{}", self.warning.replace("tachi_memory", "tachi_staff")),
                      ("{", self.warning), ("{}" + self.warning,)):
            with self.subTest(texts=texts):
                raw = "".join(texts)
                self.assertEqual(self.call(*texts), (True, raw, raw))
        raw = "{}" + self.warning
        self.assertEqual(self.call("{}", self.warning, error=True), (False, raw, raw))


class DogfoodComparisonTests(unittest.TestCase):
    def compare(self, baseline, candidate, scenarios=("first",)):
        selected = [dogfood.Scenario(name, (), lambda ctx: None) for name in scenarios]
        argv = ["dogfood", "--tachi", sys.executable, "--baseline", sys.executable]
        with patch.object(sys, "argv", argv), \
             patch.object(dogfood, "SCENARIOS", selected), \
             patch.object(dogfood, "WINDOWS_SMOKE", frozenset(scenarios)), \
             patch.object(dogfood, "run_binary", side_effect=[baseline, candidate]), \
             contextlib.redirect_stdout(io.StringIO()) as output:
            return dogfood.main(), output.getvalue()

    def test_two_binaries_that_cannot_start_do_not_pass_comparison(self):
        # Python is executable, but cannot act as a Tachi daemon. Exercise the
        # real CLI and harness failure path with isolated temporary homes.
        result = subprocess.run(
            [sys.executable, str(Path(dogfood.__file__)), "--tachi", sys.executable,
             "--baseline", sys.executable, "--only", "save_get_and_miss"],
            capture_output=True, text=True, timeout=20,
        )
        self.assertEqual(result.stdout.count("FAIL  harness"), 2, result.stdout)
        self.assertNotEqual(result.returncode, 0, result.stdout)

    def test_early_return_after_matching_checks_is_incomplete(self):
        passed = dogfood.Check("first", "row returned", "PASS", "")
        complete = dogfood.Run(checks=[passed], completed=["first"])
        interrupted = dogfood.Run(checks=[
            passed, dogfood.Check("first", "first reached ctx.done()", "FAIL", "early return"),
        ])
        for baseline, candidate in ((complete, interrupted), (interrupted, complete)):
            with self.subTest(interrupted="candidate" if candidate is interrupted else "baseline"):
                result, output = self.compare(baseline, candidate)
                self.assertNotEqual(result, 0, output)
                self.assertIn("incomplete", output.lower())

    def test_same_check_name_in_another_scenario_cannot_hide_a_regression(self):
        name = "markdown search returns the row"
        baseline = dogfood.Run(checks=[
            dogfood.Check("first", name, "PASS", ""),
            dogfood.Check("second", name, "PASS", ""),
        ], completed=["first", "second"])
        candidate = dogfood.Run(checks=[
            dogfood.Check("first", name, "FAIL", "row absent"),
            dogfood.Check("second", name, "PASS", ""),
        ], completed=["first", "second"])
        result, output = self.compare(baseline, candidate, ("first", "second"))
        self.assertNotEqual(result, 0, output)
        self.assertIn(f"REGRESSION  first / {name}", output)

    def test_later_pass_cannot_erase_failure_in_the_same_check(self):
        baseline = dogfood.Run(checks=[dogfood.Check("first", "same", "PASS", "")],
                               completed=["first"])
        candidate = dogfood.Run(checks=[
            dogfood.Check("first", "same", "FAIL", "first observation failed"),
            dogfood.Check("first", "same", "PASS", "later observation passed"),
        ], completed=["first"])
        result, output = self.compare(baseline, candidate)
        self.assertNotEqual(result, 0, output)

    def test_new_candidate_failure_is_a_regression(self):
        passed = dogfood.Check("first", "existing check", "PASS", "")
        baseline = dogfood.Run(checks=[passed], completed=["first"])
        candidate = dogfood.Run(checks=[
            passed, dogfood.Check("first", "new check", "FAIL", "new failing branch"),
        ], completed=["first"])
        result, output = self.compare(baseline, candidate)
        self.assertNotEqual(result, 0, output)
        self.assertIn("REGRESSION  first / new check", output)

    def test_completed_baseline_failures_remain_valid_comparison_data(self):
        baseline = dogfood.Run(checks=[dogfood.Check("first", "known defect", "FAIL", "")],
                               completed=["first"])
        for status in ("FAIL", "PASS"):
            with self.subTest(candidate_status=status):
                candidate = dogfood.Run(
                    checks=[dogfood.Check("first", "known defect", status, "")], completed=["first"],
                )
                result, output = self.compare(baseline, candidate)
                self.assertEqual(result, 0, output)
                self.assertEqual("FIXED       first / known defect" in output, status == "PASS")

    def test_shared_session_and_binding_renew_after_private_scenarios(self):
        def shared(ctx):
            ctx.check("live binding", ctx.bound_project == ctx.current, ctx.bound_project)
            ctx.done()

        def private(ctx):
            first.call.side_effect = RuntimeError("expired session")
            ctx.check("private ran", True, "")
            ctx.done()

        first, second = Mock(), Mock()
        for session, project in ((first, "before"), (second, "after")):
            session.call.return_value = (True, {"binding": {"session_project": project}}, "")
        chosen = [dogfood.Scenario("before", (), shared),
                  dogfood.Scenario("private", (), private, shared_daemon=False),
                  dogfood.Scenario("after", (), shared)]
        with patch.object(dogfood.Daemon, "start"), \
             patch.object(dogfood.Daemon, "cli", return_value=subprocess.CompletedProcess(["tachi"], 0, "test", "")), \
             patch.object(dogfood, "make_fixture_repo", return_value=Path("repo")), \
             patch.object(dogfood, "McpSession", side_effect=[first, second]), contextlib.redirect_stdout(io.StringIO()):
            run = dogfood.run_binary(Path(sys.executable), chosen, keep=False)
        self.assertEqual(run.completed, ["before", "private", "after"])
        self.assertEqual([c.status for c in run.checks], ["PASS"] * 3, run.checks)

    def test_private_daemon_only_run_skips_outer_shared_daemon_and_repo(self):
        def body(ctx):
            ctx.check("private only ran", True, "ok")
            ctx.done()

        private = dogfood.Scenario("private_only", ("private",), body, shared_daemon=False)
        with patch.object(dogfood.Daemon, "start", side_effect=AssertionError("outer daemon started")), \
             patch.object(dogfood, "make_fixture_repo", side_effect=AssertionError("outer repo created")), \
             patch.object(dogfood.Daemon, "cli", return_value=subprocess.CompletedProcess(["tachi"], 0, "tachi test\n", "")), \
             contextlib.redirect_stdout(io.StringIO()):
            run = dogfood.run_binary(Path(sys.executable), [private], keep=False)
        self.assertEqual(run.completed, ["private_only"])
        self.assertEqual([(c.name, c.status) for c in run.checks], [("private only ran", "PASS")])


@unittest.skipUnless(os.name == "nt", "native Windows subprocess contract")
class WindowsDaemonTests(unittest.TestCase):
    def test_waits_for_own_discovery_and_stops_the_exact_child(self):
        child_body = """
import json, os
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

class Health(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()

home = Path(os.environ["TACHI_HOME"])
assert Path(os.environ["USERPROFILE"]) == home.parent
assert Path(os.environ["TEMP"]).parent == home.parent
assert "VOYAGE_API_KEY" not in os.environ
with HTTPServer(("127.0.0.1", 0), Health) as server:
    port = server.server_port
    url = f"http://127.0.0.1:{port}/mcp"
    (home / "daemon-other.pid").write_text(json.dumps({"pid": os.getpid() + 1, "port": 1,
                                                      "url": "http://127.0.0.1:1/mcp"}))
    (home / "daemon-owned.pid").write_text(json.dumps({"pid": os.getpid(), "port": port, "url": url}))
    server.serve_forever()
"""
        spawn = subprocess.Popen

        def start_fixture(argv, **kwargs):
            self.assertEqual(argv[3], "0")
            return spawn([argv[0], "-c", child_body], **kwargs)

        with tempfile.TemporaryDirectory() as tmp, \
             patch.dict(os.environ, {"VOYAGE_API_KEY": "not-a-real-secret"}), \
             patch.object(dogfood.subprocess, "Popen", side_effect=start_fixture):
            daemon = dogfood.Daemon(Path(sys.executable), Path(tmp), 0)
            try:
                daemon.start()
                self.assertGreater(daemon.port, 1)
                self.assertIsNone(daemon.process.poll())
            finally:
                daemon.stop()
            self.assertIsNotNone(daemon.process.poll())


@unittest.skipUnless(os.name == "posix", "POSIX process groups")
class PosixTerminationTests(unittest.TestCase):
    def test_sigterm_stops_detached_daemon_with_closed_stdout(self):
        # The fake daemon inherits the CLI's bidirectional stdin. EOF also
        # releases it if the CLI dies without delivering SIGTERM.
        child = """
import os, signal, sys
from http.server import BaseHTTPRequestHandler, HTTPServer

if "--daemon" not in sys.argv:
    sys.exit(0)

def stopped(signum, frame):
    os.write(0, b"S")
    sys.exit(0)

class Health(BaseHTTPRequestHandler):
    def do_GET(self):
        # The harness probes /health only after assigning its Popen handle.
        assert self.path == "/health"
        os.write(0, b"R")
        os.read(0, 1)

signal.signal(signal.SIGTERM, stopped)
with HTTPServer(("127.0.0.1", int(sys.argv[sys.argv.index("--port") + 1])), Health) as server:
    server.timeout = 10
    server.handle_request()
"""
        for keep in (False, True):
            with self.subTest(keep=keep), tempfile.TemporaryDirectory() as tmp:
                fake = Path(tmp) / "tachi"
                fake.write_text(f"#!/bin/sh\nexec {shlex.quote(sys.executable)} -c {shlex.quote(child)} \"$@\"\n")
                fake.chmod(0o700)
                cmd = [sys.executable, dogfood.__file__, "--tachi", str(fake), "--only", "save_get_and_miss"]
                if keep:
                    cmd.append("--keep")
                control, stdin = socket.socketpair()
                with control, stdin, subprocess.Popen(cmd, env=dict(os.environ, TMPDIR=tmp),
                                                      stdin=stdin, stdout=subprocess.PIPE) as cli:
                    stdin.close()
                    control.settimeout(10)
                    try:
                        self.assertEqual(control.recv(1), b"R", "daemon ready")
                        root, = Path(tmp).glob("tachi-dogfood-*")
                        self.assertTrue((root / "home").is_dir())
                        cli.stdout.close()
                        cli.terminate()
                        self.assertEqual(cli.wait(timeout=10), 143)
                        self.assertEqual(control.recv(1), b"S", "daemon received SIGTERM")
                        self.assertEqual(root.exists(), keep)
                    finally:
                        if cli.poll() is None:
                            cli.kill()


if __name__ == "__main__":
    unittest.main()
