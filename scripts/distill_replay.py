"""Offline correction replay. Pass the path of a locally built Tachi binary.

Run with python3 scripts/distill_replay.py /absolute/path/to/tachi.
Each failure reports project, query, old decision present, stale synthesis
present, and whether the correction reached the top three.

For real captures, bind the authorized workspace and verify the prior ID.
Use tachi_memory save with storage_scope and scope set to project. File
explicit decisions under /decisions/<subject> with category decision and
supersedes=[prior_id] for a confirmed correction. Preserve the source of the
confirmation. File a verified case under /experience/<subject> with category
experience and describe conditions, action, evidence and limits. Neither
classification grants permission. This replay tests retrieval with synthetic
records, not speaker attribution, model quality or adoption in later tasks.
"""

from contextlib import closing
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from dogfood_e2e import Daemon, McpSession, make_fixture_repo, find_key, fixture_connection


def memory(client, action, **kw):
    ok, out, raw = client.call("tachi_memory", action=action, format="json", **kw)
    if not ok:
        raise RuntimeError(raw[:500])
    return out


def search(client, query):
    out = memory(client, "search", query=query)
    return [row["id"] for section in out["sections"] for row in section["rows"]]


def replay(daemon):
    def bind(name):
        root = daemon.home / name
        if not root.exists():
            root.mkdir()
            repo = make_fixture_repo(root)
            subprocess.run(["git", "-C", str(repo), "remote", "set-url", "origin",
                            f"https://example.invalid/{name}.git"], check=True)
        return McpSession(daemon.url, {"X-Tachi-Workspace-Root": str(root / "repo")})

    client = bind("orbit")

    def save(text, **kw):
        out = memory(client, "save", storage_scope="project", category="decision",
                     path="/decisions/voice", text=text, **kw)
        key = find_key(out, "id")
        if not key:
            raise RuntimeError("Missing fixture memory ID")
        return key

    prior = save("OrbitConfig 语音配置采用独立账号。旧方案。")
    summary = save("OrbitConfig 的旧版摘要要求单独注册账号。")
    # Reproduce a pre-upgrade synthesis without running a model or writing
    # any lifecycle edges. Only the throwaway project's database is opened.
    db = daemon.home / "orbit/repo/.tachi/tachi-memory.db"
    if not db.resolve().is_relative_to(daemon.home.resolve()):
        raise RuntimeError("Fixture store escaped the temporary home")
    with closing(fixture_connection(db, "rw")) as conn, conn:
        conn.execute("UPDATE memories SET source='foundry_distill', metadata=? WHERE id=?",
                     (json.dumps({"source_memory_ids": [prior]}), summary))
    if not {prior, summary}.issubset(search(client, "OrbitConfig")):
        raise RuntimeError("Precondition failed: old decision and summary must both rank")

    current = save("OrbitConfig 语音配置改用共享账号，已通过本地配置检查。"
                   "启动失败 E_ORBIT_17 时检查 VoiceBridge 连接。", supersedes=[prior])
    queries = ["OrbitConfig", "语音配置", "共享账号", "本地配置", "E_ORBIT_17",
               "VoiceBridge", "启动失败", "连接", "账号", "语音"]
    errors = []
    start = time.monotonic()
    for name in ("orbit", "other"):
        reader = bind(name)
        for query in queries:
            ids = search(reader, query)
            if name == "orbit":
                correct = current in ids[:3] and not {prior, summary}.intersection(ids)
            else:
                correct = not {prior, summary, current}.intersection(ids)
            if not correct:
                errors.append((name, query, prior in ids, summary in ids, current in ids[:3]))
    print(json.dumps({"checks": 2 * len(queries), "failures": errors,
                      "seconds": round(time.monotonic() - start, 3)}, ensure_ascii=False))
    return int(bool(errors))


def main(binary):
    with tempfile.TemporaryDirectory() as root:
        daemon = Daemon(binary.resolve(strict=True), Path(root), 0)
        daemon.env.update(TACHI_SEARCH_DISABLE_QUERY_EMBEDDING="1", MEMORY_GC_ENABLED="0")
        try:
            daemon.start()
            return replay(daemon)
        finally:
            daemon.stop()


if __name__ == "__main__":
    sys.exit(main(Path(sys.argv[1])))
