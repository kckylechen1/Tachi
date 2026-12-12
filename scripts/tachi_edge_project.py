"""Bind Edge work to an operator-selected checkout and its existing local Hub."""
from pathlib import Path
import re
import subprocess
import urllib.request

from dogfood_e2e import McpSession
from tachi_mailbox_hook import NoRedirect
from tachi_edge_jobs import file_digest


class Project:
    def __init__(self, root: Path, hub: str):
        endpoint = re.fullmatch(r"http://127\.0\.0\.1:([1-9][0-9]{0,4})/mcp", hub)
        if not endpoint or int(endpoint[1]) > 65535:
            raise ValueError("expected an explicit http://127.0.0.1:PORT/mcp Hub")
        self.hub = hub
        self.root = root.resolve(strict=True)
        checkout = subprocess.check_output(
            ["git", "-C", str(self.root), "rev-parse", "--show-toplevel"], text=True
        ).removesuffix("\n")
        if not self.root.samefile(checkout):
            raise ValueError("project root must be the checkout root")
        self.root = Path(checkout).resolve(strict=True)
        self._binding = None

    def resolve_input(self, source: Path) -> str:
        # Resolve parent aliases (including /var on macOS), but never follow a
        # file symlink into an unrelated claim scope.
        if source.is_symlink() or not source.is_file():
            raise ValueError("expected a regular project file")
        resolved = source.resolve(strict=True)
        # Git returns the on-disk checkout spelling on case-insensitive macOS.
        prefix = Path(*resolved.parts[:len(self.root.parts)])
        if not self.root.samefile(prefix):
            raise ValueError("input is outside the project checkout")
        relative = resolved.relative_to(prefix)
        if any(part.lower() in {".git", ".tachi"} for part in relative.parts):
            raise ValueError("project metadata is not an Edge input")
        name = relative.as_posix()
        if any(ord(c) < 32 or c in "*?[]\\" for c in name):
            raise ValueError("expected a literal claim path")
        return name

    def check_input(self, relative: str, digest: str):
        path = self.root / relative
        if self.resolve_input(path) != relative:
            raise ValueError("project input path changed")
        if file_digest(path)[0] != digest:
            raise ValueError("project input changed since submission")

    def connect(self, identity: str):
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect())
        session = McpSession(self.hub, {"X-Tachi-Workspace-Root": str(self.root),
                                        "X-Tachi-Agent-Identity": identity}, opener=opener)
        ok, reply, _ = session.call("tachi_memory", action="briefing", compact=True, format="json")
        details = reply.get("binding") if ok and isinstance(reply, dict) else None
        if not isinstance(details, dict):
            raise RuntimeError("missing Hub project binding")
        key = details.get("session_project")
        database = details.get("resolved_named_path")
        store = details.get("global_path")
        if (not isinstance(store, str) or not Path(store).is_absolute()
                or not isinstance(key, str) or not key or key != details.get("effective_named_project")
                or not isinstance(database, str) or not Path(database).is_absolute()
                or Path(database).resolve() != self.root / ".tachi" / "tachi-memory.db"):
            raise RuntimeError("Hub project binding does not match checkout")
        binding = dict(root=str(self.root), hub=self.hub, project=key, database=database, global_path=store)
        if self._binding is not None and binding != self._binding:
            raise RuntimeError("Hub project binding changed")
        self._binding = binding
        return session

    def binding(self) -> dict:
        if self._binding is None:
            raise RuntimeError("project binding has not been verified")
        return self._binding.copy()
