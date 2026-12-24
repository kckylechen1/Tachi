import socket
import threading
import unittest

from scripts import macos_ci_runner as runner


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

    def test_only_this_scripts_clones_are_removable(self):
        self.assertTrue(runner.JOB_NAME.fullmatch("tachi-ci-job-" + "0" * 32))
        for name in (runner.BASE, "reiclaw-ci-base", "tachi-ci-job-1", "x-tachi-ci-job-" + "0" * 32):
            self.assertFalse(runner.JOB_NAME.fullmatch(name), name)


if __name__ == "__main__":
    unittest.main()
