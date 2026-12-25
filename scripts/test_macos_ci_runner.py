import socket
import subprocess
import threading
import time
import unittest
from unittest import mock

from scripts import macos_ci_runner as runner


class SuperviseTests(unittest.TestCase):
    def waits(self, *answers):
        """How long each wait was, given GitHub's answers to removing the runner."""
        process = mock.Mock()
        process.wait.side_effect = subprocess.TimeoutExpired("run.sh", 0)
        replies = [subprocess.CompletedProcess([], int(bool(answer)), stderr=answer)
                   if isinstance(answer, str) else answer for answer in answers]
        with mock.patch.object(runner.subprocess, "run", side_effect=replies) as asked:
            runner.supervise(process, 7)
        self.assertEqual(asked.call_count, len(answers))
        return [call.kwargs["timeout"] for call in process.wait.call_args_list]

    def test_an_idle_or_vanished_runner_is_replaced(self):
        self.assertEqual(self.waits(""), [runner.IDLE_LIMIT])
        self.assertEqual(self.waits("gh: Not Found (HTTP 404)"), [runner.IDLE_LIMIT])

    def test_a_running_job_gets_its_full_time_and_no_more(self):
        self.assertEqual(self.waits("gh: still running a job (HTTP 422)"),
                         [runner.IDLE_LIMIT, runner.BUSY_LIMIT])

    def test_nothing_is_replaced_while_github_is_unreachable(self):
        offline = "error connecting to api.github.com"
        self.assertEqual(self.waits(offline, subprocess.TimeoutExpired("gh", 30),
                                    "gh: still running a job (HTTP 422)"),
                         [runner.IDLE_LIMIT, 60, 60, runner.BUSY_LIMIT])


class RelayTests(unittest.TestCase):
    def test_allows_only_hosts_ci_downloads_from(self):
        for host in ("github.com", "api.github.com", "codeload.github.com",
                     "pipelinesghubeus7.actions.githubusercontent.com",
                     "release-assets.githubusercontent.com", "index.crates.io", "static.crates.io",
                     "static.rust-lang.org", "productionresultssa0.blob.core.windows.net"):
            self.assertTrue(runner.RELAY_HOSTS.fullmatch(host), host)
        for host in ("example.com", "github.com.example.com", "evilgithub.com", "gist.github.com",
                     "other.blob.core.windows.net", "localhost", "192.168.1.1", "router.lan"):
            self.assertFalse(runner.RELAY_HOSTS.fullmatch(host), host)

    def test_refuses_other_hosts_ports_and_methods(self):
        with runner.RelayServer(("127.0.0.1", 0), runner.Relay) as server:
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                for request in ("CONNECT example.com:443 HTTP/1.1", "CONNECT github.com:22 HTTP/1.1",
                                "CONNECT 127.0.0.1:443 HTTP/1.1", "GET http://github.com/ HTTP/1.1"):
                    with socket.create_connection(server.server_address, timeout=5) as client:
                        client.sendall(f"{request}\r\nHost: x\r\n\r\n".encode())
                        self.assertTrue(client.recv(64).startswith(b"HTTP/1.1 403"), request)
            finally:
                server.shutdown()

    def test_a_guest_cannot_exhaust_the_host(self):
        with runner.RelayServer(("127.0.0.1", 0), runner.Relay) as server:
            threading.Thread(target=server.serve_forever, daemon=True).start()
            held = []
            try:
                for _ in range(runner.RELAY_CONNECTIONS):
                    held.append(socket.create_connection(server.server_address, timeout=5))
                with socket.create_connection(server.server_address, timeout=5) as extra:
                    self.assertEqual(extra.recv(1), b"")
                # A finished connection gives its slot back.
                held.pop().close()
                for _ in range(50):
                    with socket.create_connection(server.server_address, timeout=5) as again:
                        try:
                            again.sendall(b"GET / HTTP/1.1\r\n\r\n")
                            if again.recv(64).startswith(b"HTTP/1.1 403"):
                                break
                        except ConnectionError:
                            pass
                    time.sleep(0.05)
                else:
                    self.fail("slot was not released")
            finally:
                for client in held:
                    client.close()
                server.shutdown()

    def test_a_failed_thread_start_gives_its_slot_back(self):
        with runner.RelayServer(("127.0.0.1", 0), runner.Relay) as server:
            with mock.patch.object(threading.Thread, "start", side_effect=RuntimeError):
                for _ in range(runner.RELAY_CONNECTIONS + 1):
                    with self.assertRaises(RuntimeError):
                        server.process_request(mock.Mock(), ("127.0.0.1", 1))

    def test_only_this_scripts_clones_are_removable(self):
        self.assertTrue(runner.JOB_NAME.fullmatch("tachi-ci-job-" + "0" * 32))
        for name in (runner.BASE, "reiclaw-ci-base", "tachi-ci-job-1", "x-tachi-ci-job-" + "0" * 32):
            self.assertFalse(runner.JOB_NAME.fullmatch(name), name)


if __name__ == "__main__":
    unittest.main()
