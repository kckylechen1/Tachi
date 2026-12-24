import socket
import threading
import time
import unittest

from scripts import macos_ci_runner as runner


class WatchdogTests(unittest.TestCase):
    def verdicts(self, *states):
        since = {}
        return [runner.stuck_since(state, since, at * 60) for at, state in states]

    def test_replaces_a_runner_that_stays_offline_or_busy(self):
        idle, busy, gone = (True, False), (True, True), (False, True)
        self.assertEqual(self.verdicts((0, idle), (600, idle)), [None, None])
        self.assertEqual(self.verdicts((0, busy), (50, busy), (71, busy)), [None, None, "busy"])
        self.assertEqual(self.verdicts((0, gone), (9, gone), (11, gone)), [None, None, "offline"])

    def test_recovery_and_unanswered_checks_do_not_count_as_failures(self):
        idle, gone = (True, False), (False, False)
        self.assertEqual(self.verdicts((0, gone), (9, idle), (11, gone), (20, gone)), [None] * 4)
        self.assertEqual(self.verdicts((0, idle), (30, None), (600, None)), [None] * 3)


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

    def test_only_this_scripts_clones_are_removable(self):
        self.assertTrue(runner.JOB_NAME.fullmatch("tachi-ci-job-" + "0" * 32))
        for name in (runner.BASE, "reiclaw-ci-base", "tachi-ci-job-1", "x-tachi-ci-job-" + "0" * 32):
            self.assertFalse(runner.JOB_NAME.fullmatch(name), name)


if __name__ == "__main__":
    unittest.main()
