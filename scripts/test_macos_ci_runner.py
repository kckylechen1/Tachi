import socket
import subprocess
import threading
import time
import unittest
from unittest import mock

from scripts import macos_ci_runner as runner


class SuperviseTests(unittest.TestCase):
    def replaced_at(self, answer, job_at=None):
        """The minute a VM that never exits is replaced. `answer` maps a minute
        to GitHub's reply; `job_at` is when the runner reports a job."""
        clock, jobs, process = [0.0], [], mock.Mock()

        def wait(timeout):
            clock[0] += timeout
            if job_at is not None and not jobs and clock[0] >= job_at * 60:
                runner.note_jobs(["Listening for Jobs\n", "Running job: Rust workspace\n"], jobs)
            raise subprocess.TimeoutExpired("run.sh", timeout)

        def ask(*_, **__):
            reply = answer(clock[0] / 60)
            if reply is None:
                raise subprocess.TimeoutExpired("gh", 30)
            return subprocess.CompletedProcess([], int(bool(reply)), stderr=reply)

        process.wait.side_effect = wait
        with mock.patch.object(runner.time, "monotonic", lambda: clock[0]), \
                mock.patch.object(runner.subprocess, "run", side_effect=ask):
            runner.supervise(process, 7, jobs)
        return clock[0] / 60

    def test_an_idle_or_vanished_runner_is_replaced(self):
        self.assertEqual(self.replaced_at(lambda _: ""), 30)
        self.assertEqual(self.replaced_at(lambda _: "gh: Not Found (HTTP 404)"), 30)

    def test_a_job_gets_its_full_time_and_no_more(self):
        busy = "gh: still running a job (HTTP 422)"
        self.assertEqual(self.replaced_at(lambda _: busy, job_at=5), 75)
        self.assertEqual(self.replaced_at(lambda _: busy), 100)

    def test_an_outage_neither_cuts_a_job_short_nor_keeps_a_dead_vm(self):
        for silence in (None, "error connecting to api.github.com"):
            self.assertEqual(self.replaced_at(lambda _: silence), 100)
            self.assertEqual(self.replaced_at(lambda _: silence, job_at=95), 165)
            self.assertEqual(self.replaced_at(lambda at: silence if at < 40 else ""), 40)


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
