#!/usr/bin/env python3
"""Run the macOS CI job on this Mac, one disposable VM per job.

`prepare` provisions the stopped base VM and proves its network isolation.
`serve` clones that base, registers the clone as a single-job GitHub runner,
and deletes it afterwards. launchd repeats `serve`. The clone receives only a
one-job registration; `gh` and its credentials stay on the host, and no host
directory is shared. The guest reaches the host on one port, a CONNECT relay
that only opens the hosts CI downloads from. See
docs/engineering/operations/ci-scheduling.md.
"""
from __future__ import annotations

import fcntl
import hashlib
import http.server
import ipaddress
import os
from pathlib import Path
import re
import secrets
import signal
import socket
import socketserver
import subprocess
import sys
import threading
import time
import uuid

ROOT = Path.home() / "Library/Application Support/TachiCI"
TART = str(ROOT / "tools/tart.app/Contents/MacOS/tart")
REPO = "kckylechen1/Tachi"
LABEL = "tachi-macos-vm"
BASE = "tachi-ci-base"
JOB_NAME = re.compile(r"tachi-ci-job-[0-9a-f]{32}")
RUST = "1.99.1"
POWERSHELL = "powershell-7.7.1-osx-arm64.tar.gz"
POWERSHELL_SHA256 = "3f52dfa9246041c054f5014f43662e0823c25ad4a0e61401c878ad15b7863e27"
GH = "/opt/homebrew/bin/gh"
RELAY_PORT = 8119
PROXY = f"http://127.0.0.1:{RELAY_PORT}"
RELAY_HOSTS = re.compile(
    r"(api\.|codeload\.)?github\.com|([a-z0-9-]+\.)+githubusercontent\.com"
    r"|(index\.|static\.)?crates\.io|static\.rust-lang\.org"
    r"|productionresultssa[0-9]+\.blob\.core\.windows\.net")
# Softnet drops guest traffic to private networks and, except for the relay,
# to the host.
NETWORK = ["--net-softnet-block=out @host,in 0.0.0.0/0",
           f"--net-softnet-allow=out proto tcp @host port {RELAY_PORT}"]


def tart(*args: str, **kwargs) -> subprocess.CompletedProcess:
    return subprocess.run([TART, *args], check=True, **kwargs)


def guest(vm: str, script: str, *args: str, **kwargs) -> subprocess.CompletedProcess:
    """Run a script as the guest's `admin` user."""
    shell = ["/bin/bash", "-euo", "pipefail", "-c", script, "guest", *args]
    return tart("exec", "-i", vm, "/usr/bin/sudo", "-n", "-H", "-u", "admin", *shell, **kwargs)


def local_vms() -> list[str]:
    return tart("list", "--source", "local", "-q", capture_output=True, text=True).stdout.split()


def remove_job_vms() -> None:
    """Delete only the clones this script names; the caller holds the lock."""
    for vm in filter(JOB_NAME.fullmatch, local_vms()):
        subprocess.run([TART, "stop", vm, "--timeout", "20"], capture_output=True)
        tart("delete", vm)


def boot(vm: str) -> subprocess.Popen:
    process = subprocess.Popen(
        [TART, "run", "--no-graphics", "--no-audio", "--no-clipboard", *NETWORK, vm])
    for _ in range(120):
        if process.poll() is not None:
            raise SystemExit(f"{vm} stopped while booting")
        if subprocess.run([TART, "exec", vm, "/usr/bin/true"], capture_output=True).returncode == 0:
            return process
        time.sleep(2)
    process.terminate()
    raise SystemExit(f"{vm} did not boot")


def gateway_of(vm: str) -> str:
    route = guest(vm, "/sbin/route -n get default", capture_output=True, text=True).stdout
    return str(ipaddress.ip_address(re.search(r"gateway: (\S+)", route).group(1)))


def pump(source: socket.socket, sink: socket.socket) -> None:
    try:
        while data := source.recv(1 << 16):
            sink.sendall(data)
    except OSError:
        pass
    for sock, side in ((sink, socket.SHUT_WR), (source, socket.SHUT_RD)):
        try:
            sock.shutdown(side)
        except OSError:
            pass


def splice(client: socket.socket, upstream: socket.socket) -> None:
    for sock in (client, upstream):
        sock.settimeout(None)
    back = threading.Thread(target=pump, args=(upstream, client), daemon=True)
    back.start()
    pump(client, upstream)
    back.join()


class Relay(socketserver.StreamRequestHandler):
    """Host side: tunnel TLS to an allowed host; refuse everything else."""

    timeout = 30

    def handle(self) -> None:
        request = self.rfile.readline(1024).decode("latin-1")
        while self.rfile.readline(8192) not in (b"\r\n", b"\n", b""):
            pass
        target = re.fullmatch(r"CONNECT ([a-z0-9.-]+):443 HTTP/1\.[01]\r?\n", request)
        if not target or not RELAY_HOSTS.fullmatch(target.group(1)):
            if request:
                print(f"relay refused {request.strip()!r}", flush=True)
            self.wfile.write(b"HTTP/1.1 403 Forbidden\r\n\r\n")
            return
        try:
            upstream = socket.create_connection((target.group(1), 443), timeout=30)
        except OSError:
            self.wfile.write(b"HTTP/1.1 502 Bad Gateway\r\n\r\n")
            return
        with upstream:
            self.wfile.write(b"HTTP/1.1 200 Connection established\r\n\r\n")
            splice(self.connection, upstream)


class Forward(socketserver.BaseRequestHandler):
    """Guest side: carry a loopback connection to the relay."""

    gateway = ""

    def handle(self) -> None:
        with socket.create_connection((self.gateway, RELAY_PORT), timeout=30) as upstream:
            splice(self.request, upstream)


class RelayServer(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True


def forward(gateway: str) -> None:
    Forward.gateway = str(ipaddress.ip_address(gateway))
    RelayServer(("127.0.0.1", RELAY_PORT), Forward).serve_forever()


def start_relay(vm: str) -> None:
    """Serve the relay on the VM's bridge address and expose it at PROXY.

    macOS stops non-Apple programs (cargo, rustup, node) from opening
    connections to the local subnet. Root is exempt, so a root process in the
    guest forwards from loopback.
    """
    gateway = gateway_of(vm)
    server = RelayServer((gateway, RELAY_PORT), Relay)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    with open(__file__, "rb") as source:
        subprocess.Popen([TART, "exec", "-i", vm, "/usr/bin/sudo", "-n", "/usr/bin/python3", "-",
                          "forward", gateway], stdin=source)
    guest(vm, 'for _ in {1..30}; do nc -z 127.0.0.1 "$1" 2>/dev/null && exit; sleep 1; done; exit 1',
          str(RELAY_PORT))


def check_isolation(vm: str) -> None:
    """GitHub must answer through the relay; nothing else on the host may."""
    gateway = gateway_of(vm)
    marker = secrets.token_hex(12).encode()

    class Probe(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.end_headers()
            self.wfile.write(marker)

        def log_message(self, *args):
            pass

    with http.server.HTTPServer(("0.0.0.0", 0), Probe) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            curl = ["/usr/bin/curl", "--noproxy", "*", "-fsS", "--max-time", "4"]
            # The probe must be live on that very address, or silence proves nothing.
            for address in ("127.0.0.1", str(gateway)):
                url = f"http://{address}:{server.server_port}/"
                if subprocess.check_output([*curl, url]) != marker:
                    raise SystemExit("host probe is not answering")
            guest(vm, '/usr/bin/curl -fsS --proxy "$1" --max-time 20 -o /dev/null '
                      'https://api.github.com/meta', PROXY)
            if subprocess.run([TART, "exec", vm, "/usr/bin/curl", "-fsS", "--proxy", PROXY, "--max-time",
                               "20", "https://example.com/"], capture_output=True).returncode == 0:
                raise SystemExit("relay opened a host outside its list")
            reached = subprocess.run([TART, "exec", vm, *curl, url], capture_output=True)
        finally:
            server.shutdown()
    if reached.returncode not in (7, 28):
        raise SystemExit(f"guest is not isolated from the host (curl exit {reached.returncode})")


def prepare() -> None:
    """Provision the base VM in place. Create it first; see the runbook."""
    ready = ROOT / "base-ready"
    ready.unlink(missing_ok=True)
    archive = (ROOT / "artifacts" / POWERSHELL).read_bytes()
    if hashlib.sha256(archive).hexdigest() != POWERSHELL_SHA256:
        raise SystemExit("PowerShell archive does not match its pinned digest")
    process = boot(BASE)
    try:
        start_relay(BASE)
        check_isolation(BASE)
        guest(BASE, """
            # Names resolve outside the host; downloads go through the relay.
            # Changing resolvers briefly drops connections, so do it first.
            sudo -n networksetup -setdnsservers Ethernet 223.5.5.5 119.29.29.29
            sudo -n mkdir -p /usr/local/bin /usr/local/microsoft/powershell/7
            sudo -n tar xzf - -C /usr/local/microsoft/powershell/7
            sudo -n chmod +x /usr/local/microsoft/powershell/7/pwsh
            sudo -n ln -sfn /usr/local/microsoft/powershell/7/pwsh /usr/local/bin/pwsh
        """, input=archive)
        # The hosted image exports ImageOS/ImageVersion; the workflow keys its
        # Rust cache on them. A fresh version per preparation retires old caches.
        guest(BASE, """
            # The guest agent grew the volume on first boot.
            df -g / | awk 'NR==2 && $4 < 60 {exit 1}'
            export https_proxy="$3" PATH="$HOME/.cargo/bin:/usr/local/bin:/opt/homebrew/bin:$PATH"
            rustup toolchain install "$1" --profile minimal --component clippy --component rustfmt
            cd "$HOME/actions-runner"
            test -x run.sh
            printf 'ImageOS=macos%s\\nImageVersion=%s\\nLANG=en_US.UTF-8\\n' \\
                "$(sw_vers -productVersion | cut -d. -f1)" "$2" > .env
            pwsh -NoLogo -NoProfile -Command '$PSVersionTable.PSVersion.ToString()'
            df -h / | tail -1
            sync
        """, RUST, time.strftime("tachi-%Y%m%d.%H%M%S", time.gmtime()), PROXY)
        tart("stop", BASE, "--timeout", "120")
        process.wait()
    finally:
        if process.poll() is None:
            subprocess.run([TART, "stop", BASE, "--timeout", "20"], capture_output=True)
    ready.touch()


def serve() -> None:
    if not (ROOT / "base-ready").exists():
        raise SystemExit("base VM is not prepared")
    remove_job_vms()
    vm = f"tachi-ci-job-{uuid.uuid4().hex}"
    try:
        tart("clone", BASE, vm)
        boot(vm)
        start_relay(vm)
        config = subprocess.run(
            [GH, "api", "--method", "POST", f"repos/{REPO}/actions/runners/generate-jitconfig",
             "-f", f"name={vm}", "-F", "runner_group_id=1", "-f", f"labels[]={LABEL}",
             "-f", "work_folder=_work", "--jq", ".encoded_jit_config"],
            check=True, stdout=subprocess.PIPE).stdout
        guest(vm, """
            IFS= read -r config
            test -n "$config"
            cd "$HOME/actions-runner"
            export https_proxy="$1" HTTPS_PROXY="$1" no_proxy=localhost,127.0.0.1,::1
            export NO_PROXY="$no_proxy" PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
            exec ./run.sh --jitconfig "$config"
        """, PROXY, input=config)
    finally:
        remove_job_vms()


def main() -> None:
    os.umask(0o077)
    os.environ["PATH"] = f"{ROOT}/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin"
    os.environ["TART_NO_AUTO_PRUNE"] = "1"
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    if len(sys.argv) == 3 and sys.argv[1] == "forward":
        return forward(sys.argv[2])
    commands = {"prepare": prepare, "serve": serve}
    if len(sys.argv) != 2 or sys.argv[1] not in commands:
        raise SystemExit(f"usage: {Path(sys.argv[0]).name} prepare|serve")
    with (ROOT / "runner.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        commands[sys.argv[1]]()


if __name__ == "__main__":
    main()
