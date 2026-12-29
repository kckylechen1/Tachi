"""Memory read-boundary HTTP scenarios registered by dogfood_e2e."""

from __future__ import annotations

import datetime as dt
import json
import math
import sqlite3
import subprocess
import time
import urllib.request
from contextlib import closing
from pathlib import Path
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from dogfood_e2e import Context


def register_scenarios(scenario, find_key, make_fixture_repo, Daemon, McpSession, free_port, fixture_connection):
    @scenario("periodic-maintenance")
    def periodic_checkpoint_preserves_readiness_with_an_external_reader(ctx: Context) -> None:
        """Exercise the real timer, runtime writer gate and readiness route."""
        root = ctx.daemon.home / f"periodic-maintenance-{ctx.tag}"
        daemon = Daemon(ctx.daemon.tachi, root, free_port())
        daemon.env.update({"TACHI_WAL_CHECKPOINT_SECS": "30", "MEMORY_GC_ENABLED": "0",
                           "TACHI_SEARCH_DISABLE_QUERY_EMBEDDING": "1"})
        db = daemon.app_home / "global" / "tachi-memory.db"
        marker = f"periodic-{ctx.tag}"
        reader = None
        try:
            daemon.start()
            session = McpSession(daemon.url)
            def save(suffix):
                memory_id = f"{marker}-{suffix}"
                ok, saved, raw = session.call(
                    "tachi_memory", action="save", kind="memory", format="json",
                    id=memory_id, storage_scope="global", path=f"/scratch/{memory_id}",
                    text=f"{memory_id} records a maintenance checkpoint fixture.",
                )
                ctx.require(f"periodic maintenance saves {suffix} through HTTP",
                            ok and find_key(saved, "id") == memory_id, raw)
                return memory_id
            save("before")
            reader = sqlite3.connect(f"{db.as_uri()}?mode=ro", uri=True)
            reader.execute("BEGIN")
            reader.execute("SELECT COUNT(*) FROM memories").fetchone()
            after_id = save("after")
            # This row is only an observation marker in the disposable fixture;
            # its deletion proves the actual periodic tick completed.
            with closing(fixture_connection(db, "rw")) as fixture:
                fixture.execute(
                    "INSERT INTO hard_state(namespace,key,value_json,version,created_at,updated_at) "
                    "VALUES ('capture_manifest', ?, ?, 1, ?, ?)",
                    (marker, json.dumps({"expires_at": "2000-01-01T00:00:00Z"}),
                     "2000-01-01T00:00:00Z", "2000-01-01T00:00:00Z"),
                )
                fixture.commit()
            samples, failures, observed = [], [], False
            deadline = time.monotonic() + 45
            while time.monotonic() < deadline:
                started = time.monotonic()
                try:
                    with urllib.request.urlopen(f"http://127.0.0.1:{daemon.port}/health", timeout=1) as response:
                        ready = json.load(response).get("db_ready") is True
                    if not ready:
                        failures.append("db_ready=false")
                except OSError as error:
                    failures.append(type(error).__name__)
                samples.append((time.monotonic() - started) * 1000)
                with closing(sqlite3.connect(f"{db.as_uri()}?mode=ro", uri=True)) as observation:
                    observed = observation.execute(
                        "SELECT 1 FROM hard_state WHERE namespace='capture_manifest' AND key=?", (marker,)
                    ).fetchone() is None
                if observed:
                    break
                time.sleep(0.2)
            ctx.require("periodic maintenance tick completed while snapshot was held", observed,
                        {"samples": len(samples), "failures": failures})
            ctx.check("readiness stays responsive through the periodic checkpoint", not failures,
                      {"samples": len(samples), "max_ms": round(max(samples), 2), "failures": failures})
            ctx.check("external reader retains its original snapshot",
                      reader.execute("SELECT 1 FROM memories WHERE id=?", (after_id,)).fetchone() is None,
                      "new HTTP write is outside the original snapshot")
            reader.rollback()
            reader.close()
            reader = None
            ok, found, raw = session.call("tachi_memory", action="get", id=after_id, format="json")
            ctx.check("committed HTTP write survives the busy checkpoint",
                      ok and find_key(found, "id") == after_id, raw)
        finally:
            if reader is not None:
                reader.close()
            daemon.stop()
        ctx.done()

    @scenario("foundry-replay")
    def restart_recovers_a_foundry_backlog_larger_than_the_channel(ctx: Context) -> None:
        """Run a durable crash backlog through the real startup and scheduler workers."""
        root = ctx.daemon.home / f"foundry-replay-{ctx.tag}"
        daemon = Daemon(ctx.daemon.tachi, root, free_port())
        daemon.env.update({"MEMORY_GC_ENABLED": "0", "TACHI_SEARCH_DISABLE_QUERY_EMBEDDING": "1"})
        db = daemon.app_home / "global" / "tachi-memory.db"
        marker = f"foundry-replay-{ctx.tag}"
        memory_id = f"{marker}-memory"
        job_count = 260  # Exceeds the real 256-slot Foundry channel.
        try:
            daemon.start()
            session = McpSession(daemon.url)
            ok, saved, raw = session.call(
                "tachi_memory", action="save", format="json", id=memory_id,
                storage_scope="global", path=f"/scratch/{memory_id}",
                text=f"{marker} records a durable restart recovery checkpoint.",
            )
            ctx.require("replay fixture is saved through HTTP",
                        ok and find_key(saved, "id") == memory_id, raw)
            daemon.stop()
            created = dt.datetime.now(dt.timezone.utc).isoformat()
            # Seed only the stopped disposable daemon's ordinary queue table.
            # Empty, uniquely scoped forget sweeps are provider-free real jobs;
            # different paths give them independent event claims.
            with closing(fixture_connection(db, "rw")) as fixture, fixture:
                fixture.executemany(
                    "INSERT INTO foundry_jobs "
                    "(id,kind,lane,status,target_db,path_prefix,memory_ids,target_agent_id,"
                    "requested_by,metadata,created_at,updated_at) "
                    "VALUES (?,'forget_sweep','reasoning','queued','global',?,'[]',?,?,?,?,?)",
                    [(f"{marker}-{index:04}", f"/scratch/{marker}/{index}", marker, marker,
                      json.dumps({"fixture": marker, "index": index}), created, created)
                     for index in range(job_count)],
                )
            daemon.start()
            states = {}
            deadline = time.monotonic() + 75
            while time.monotonic() < deadline:
                with closing(fixture_connection(db, "ro")) as observation:
                    states = dict(observation.execute(
                        "SELECT status, COUNT(*) FROM foundry_jobs WHERE requested_by=? GROUP BY status",
                        (marker,),
                    ))
                if states == {"completed": job_count}:
                    break
                time.sleep(0.2)
            ctx.require("restart drains the durable tail beyond channel capacity",
                        states == {"completed": job_count}, states)
            with closing(fixture_connection(db, "ro")) as observation:
                tail = observation.execute(
                    "SELECT status FROM foundry_jobs WHERE id=?", (f"{marker}-{job_count - 1:04}",)
                ).fetchone()
            ctx.check("last durable job survives bounded replay", tail == ("completed",), tail)

            receipts = [json.loads(path.read_text())
                        for path in sorted(daemon.app_home.glob("daemon-*.pid"))]
            info = receipts[0] if len(receipts) == 1 else {}
            if (daemon.process is None or info.get("pid") != daemon.process.pid
                    or info.get("port") != daemon.port or str(info.get("global_db")) != str(db)
                    or not info.get("internal_proxy_token")):
                raise RuntimeError("replay owner discovery did not match its daemon")
            owner = McpSession(daemon.url)
            owner.headers.update({"X-Tachi-Owner-Tool": "tachi_status",
                                  "X-Tachi-Internal-Proxy-Token": info["internal_proxy_token"]})
            ok, status, raw = owner.call("tachi_status", format="json")
            jobs = status.get("jobs", {}) if isinstance(status, dict) else {}
            terminal = jobs.get("terminal_history")
            ctx.check("HTTP status retains the recovered terminal queue evidence",
                      ok and type(terminal) is int and terminal >= job_count, jobs)
            session = McpSession(daemon.url)
            ok, found, raw = session.call("tachi_memory", action="get", id=memory_id, format="json")
            ctx.check("HTTP memory remains readable after replay",
                      ok and find_key(found, "id") == memory_id, raw)
        finally:
            daemon.stop()
        ctx.done()

    @scenario("wiki-lint")
    def wiki_lint_keeps_ordered_similarity_and_alert_counts(ctx: Context) -> None:
        """Write actual Wiki pages and exercise owner lint plus ordinary alerts."""
        root = ctx.daemon.home / f"wiki-lint-{ctx.tag}"
        daemon = Daemon(ctx.daemon.tachi, root, free_port())
        daemon.env.update({"MEMORY_GC_ENABLED": "0", "TACHI_SEARCH_DISABLE_QUERY_EMBEDDING": "1"})
        prefix = f"/wiki/lint-{ctx.tag}"
        # Twenty distinct terms: a/b/d have equal frequencies but different
        # text; c shares 19/20, at the strict duplicate threshold boundary.
        terms = "durable queue replay preserves ordered jobs across restart while bounded batches retain pending work until available workers complete every task".split()
        bodies = {"a": terms, "b": list(reversed(terms)),
                  "c": [*terms[:-1], "receipt"], "d": terms[1:] + terms[:1]}
        ids = {}
        try:
            daemon.start()
            session = McpSession(daemon.url)
            for name, words in bodies.items():
                ok, saved, raw = session.call(
                    "tachi_memory", action="save", kind="wiki", format="json", title=f"Queue replay {name}",
                    text=" ".join(words), path=f"{prefix}/{name}", storage_scope="global", force=True,
                )
                ids[name] = find_key(saved, "id")
                ctx.require(f"Wiki lint page {name} is written through HTTP",
                            ok and bool(ids[name]), raw)
            ctx.require("all four Wiki paths retain distinct rows", len(set(ids.values())) == 4, ids)

            receipts = [json.loads(path.read_text())
                        for path in sorted(daemon.app_home.glob("daemon-*.pid"))]
            info = receipts[0] if len(receipts) == 1 else {}
            db = daemon.app_home / "global" / "tachi-memory.db"
            if (daemon.process is None or info.get("pid") != daemon.process.pid
                    or info.get("port") != daemon.port or str(info.get("global_db")) != str(db)
                    or not info.get("internal_proxy_token")):
                raise RuntimeError("Wiki lint owner discovery did not match its daemon")
            owner = McpSession(daemon.url)
            owner.headers.update({"X-Tachi-Owner-Tool": "wiki_lint",
                                  "X-Tachi-Internal-Proxy-Token": info["internal_proxy_token"]})
            ok, lint, raw = owner.call(
                "wiki_lint", path_prefix=prefix, checks=["duplicates"], limit=25,
                persist_stale=False,
            )
            pairs = lint.get("duplicates") if isinstance(lint, dict) else None
            ctx.require("owner HTTP lint returns duplicate pairs", ok and isinstance(pairs, list), raw)
            expected = [(ids[left], ids[right], f"{prefix}/{left}", f"{prefix}/{right}")
                        for left, right in [("a", "b"), ("a", "d"), ("b", "d")]]
            actual = [(pair.get("left_id"), pair.get("right_id"),
                       pair.get("left_path"), pair.get("right_path")) for pair in pairs]
            expected_similarity = 20 / (math.sqrt(20) * math.sqrt(20))
            ctx.check("lint preserves ordered pairs and the strict duplicate boundary",
                      actual == expected and all(pair.get("similarity") == expected_similarity for pair in pairs),
                      pairs)
            ctx.check("lint skips stale persistence",
                      lint.get("stale_persisted") is False,
                      {"stale_persisted": lint.get("stale_persisted")})
            ok, alerts, raw = session.call("tachi_memory", action="alerts", format="json")
            counts = find_key(alerts, "wiki_counts")
            ctx.check("ordinary HTTP alerts see the same controlled duplicate pairs",
                      ok and isinstance(counts, dict) and counts.get("duplicates") == len(expected), counts)
        finally:
            daemon.stop()
        ctx.done()

    @scenario("memory", "evidence-references")
    def fresh_reader_can_trace_memory_evidence(ctx: Context) -> None:
        needle = f"RelayLatch{ctx.tag}"
        path = f"/scratch/relay/{ctx.tag}"
        version_fields = ("revision", "timestamp", "valid_from", "valid_until")
        refs = ["workshop/relay#42", "https://github.com/workshop/relay/pull/73"]
        ok, saved, raw = ctx.session.call(
            "tachi_memory", action="save", storage_scope="project", format="json",
            path=path, text=f"{needle} closes only after calibration.",
            references=refs, metadata={"private_note": "do-not-project", "revision": 999},
            valid_from="2024-01-01T00:00:00Z", valid_until="2099-01-01T00:00:00Z",
        )
        record = find_key(saved, "id")
        ctx.require("writer stores a decision with two evidence links", ok and bool(record), raw)
        reader = ctx.connect(**ctx.workspace_headers, **{"X-Tachi-Agent-Identity": f"reader-{ctx.tag}"})
        for action in ("search", "ask", "briefing"):
            ok, response, raw = reader.call(
                "tachi_memory", action=action, query=needle, format="json",
                enable_rerank=False, **({"content_scope": "memory"} if action != "briefing" else {}),
            )
            ctx.require(f"{action} returns a response", ok and isinstance(response, dict), raw)
            if action == "search":
                rows = [row for section in response["sections"] for row in section["rows"]]
            elif action == "ask":
                rows = response["thinking"]["key_evidence"]
            else:
                rows = response.get("memories", [])
            hit = next((row for row in rows if row["id"] == record), None)
            ctx.require(f"{action} finds the decision in the writer's project",
                        hit is not None and hit.get("db") == "project", rows)
            ctx.check(f"{action} carries both exact links without arbitrary metadata",
                      hit.get("references") == refs and "metadata" not in hit and "do-not-project" not in raw, hit)
            if action == "search":
                ok, entry, raw = reader.call("tachi_memory", action="get", id=hit["id"], format="json")
                ctx.require("the returned ID resolves to the original typed evidence",
                            ok and entry.get("id") == record and
                            [ref["ref"] for ref in entry["metadata"]["evidence_refs_v1"]] == refs, raw)
            ctx.check(f"{action} identifies the same version and validity window as get",
                      all(hit.get(key) is not None and hit[key] == entry.get(key) for key in version_fields),
                      {key: (hit.get(key), entry.get(key)) for key in version_fields})
        correction = f"{needle} also requires the isolation check."
        ok, updated, raw = ctx.session.call(
            "tachi_memory", action="save", id=record, path=path, text=correction,
            storage_scope="project", references=["workshop/relay#74"], format="json",
        )
        ctx.require("the writer updates the same record", ok and find_key(updated, "id") == record, raw)
        ok, current, raw = reader.call("tachi_memory", action="get", id=record, format="json")
        ctx.check("reader can detect a stale decision and recover the correction",
                  ok and current.get("text") == correction and current.get("db") == "project"
                  and isinstance(entry.get("revision"), int) and entry["revision"] != 999
                  and current.get("revision", -1) > entry["revision"], raw)
        ctx.done()

    @scenario("memory", "temporal-cue")
    def out_of_range_cues_preserve_save_time_validity(ctx: Context) -> None:
        for name, text in [
            ("tomorrow", "Conversation recorded 9999-12-30: ship tomorrow"),
            ("range", "Role held from 9999-12-31 until 2026-01-01"),
        ]:
            ok, saved, raw = ctx.session.call(
                "tachi_memory", action="save", text=text,
                path=f"/scratch/dogfood/{ctx.tag}/{name}", format="json",
            )
            memory_id = find_key(saved, "id")
            ctx.require(f"{name} note saved", ok and bool(memory_id), raw)
            ok, got, raw = ctx.session.call(
                "tachi_memory", action="get", id=memory_id, format="json",
            )
            ctx.check(
                f"{name} note keeps its save timestamp and has no expiry",
                ok and isinstance(got, dict) and got.get("id") == memory_id and bool(got.get("timestamp"))
                and got.get("valid_from") == got["timestamp"] and got.get("valid_until") is None,
                raw,
            )
        ctx.done()

    @scenario("memory", "cross-library-recall")
    def project_conversation_preserves_global_evidence(ctx: Context) -> None:
        query = "flywheel calibration spindle"
        cue = "主轴校准"
        entity = "MX41"
        summary = "MX41 requires a stationary spindle for calibration."
        notes = [
            ("global", "/scratch/workshop/manual",
             "Flywheel calibration spindle specifications and balancing procedure.", {}),
            ("project", "/scratch/lathe/setup",
             "Flywheel calibration spindle requirements for the lathe workshop. Stop the MX41 spindle before calibration.",
             dict(summary=summary, keywords=[cue, "stationary spindle"], entities=[entity])),
        ]
        saved_ids = []
        for store, path, text, metadata in notes:
            session = ctx.connect() if store == "global" else ctx.session
            ok, saved, raw = session.call(
                "tachi_memory", action="save", storage_scope=store, path=path,
                text=text, format="json", **metadata,
            )
            ctx.require(f"saved {path}", ok and isinstance(saved, dict) and bool(saved.get("id")), raw)
            saved_ids.append(saved["id"])
        reader = ctx.connect(**ctx.workspace_headers, **{"X-Tachi-Agent-Identity": f"reader-{ctx.tag}"})
        ok, brief, raw = reader.call("tachi_memory", action="briefing", format="json")
        ctx.require("fresh reader binds to the writer's project",
                    ok and bool(ctx.bound_project) and find_key(brief, "session_project") == ctx.bound_project, raw)
        ok, got, raw = reader.call("tachi_memory", action="get", id=saved_ids[1], format="json")
        ctx.require("fresh reader gets the summary, keyword and exact entity",
                    ok and isinstance(got, dict) and got.get("id") == saved_ids[1]
                    and got.get("summary") == summary and cue in got.get("keywords", [])
                    and entity in got.get("entities", []), raw)

        expected = {"stopped_at": "project_match", "global_layer": "not_searched",
                    "if_shared": {"read_library": "global"}}

        def lookup(session, term, **options):
            ok, found, raw = session.call(
                "tachi_memory", action="search", query=term, content_scope="memory",
                format="json", top_k=5, enable_rerank=False, **options,
            )
            # Check names are comparison keys across independent fixture homes.
            route = "explicit project" if "project" in options else options or "default routing"
            ctx.require(f"search completed with {route}",
                        ok and isinstance(found, dict) and found.get("status") == "completed", raw)
            return found.get("library_coverage"), [row for section in found["sections"] for row in section["rows"]]

        coverage, workspace_rows = lookup(ctx.session, query)
        ctx.check("a project hit identifies the deferred global layer", coverage == expected, coverage)
        ctx.check("workspace notes answer the first search",
                  any(row["id"] == saved_ids[1] for row in workspace_rows)
                  and all(row["id"] != saved_ids[0] for row in workspace_rows), [r["id"] for r in workspace_rows])
        ok, answer, raw = ctx.session.call(
            "tachi_memory", action="ask", query=query, content_scope="memory", format="json",
        )
        ctx.check("ask reports the same search stop without marking project coverage partial",
                  ok and answer.get("library_coverage") == expected
                  and answer.get("recall_status") != "partial", raw)
        pinned, project_rows = lookup(ctx.session, query, project=ctx.bound_project)
        ctx.check("an explicitly project-only read stays pinned",
                  pinned is None and any(row["id"] == saved_ids[1] for row in project_rows), pinned)
        # Follow only a valid global selection. A failed check must never
        # change which library the rest of this scenario exercises.
        follow_up = coverage["if_shared"] if coverage == expected else expected["if_shared"]
        global_coverage, global_rows = lookup(ctx.session, query, **follow_up)
        ctx.check("the follow-up cannot recommend itself", global_coverage is None, global_coverage)
        ctx.check("explicit follow-up finds the global manual",
                  any(row["id"] == saved_ids[0] for row in global_rows)
                  and all(row["store"]["kind"] == "legacy_global" for row in global_rows), [r["id"] for r in global_rows])
        fallback_coverage, fallback_rows = lookup(ctx.session, "balancing procedure")
        ctx.check("automatic global fallback after a project miss has no project stop",
                  fallback_coverage is None
                  and any(row["id"] == saved_ids[0] for row in fallback_rows), fallback_rows)

        # Only the keyword contains this term. The English body and summary cannot supply it.
        _, matches = lookup(reader, cue)
        ctx.check("keyword alone recalls the project record",
                  any(row["id"] == saved_ids[1] for row in matches), matches)
        other_root = ctx.daemon.home / f"recall-other-{ctx.tag}"
        other_root.mkdir()
        other_repo = make_fixture_repo(other_root)
        subprocess.run(["git", "-C", str(other_repo), "remote", "set-url", "origin",
                        "https://github.com/kckylechen1/Dogfood-Recall-Other.git"], check=True)
        foreign = ctx.connect(**{"X-Tachi-Workspace-Root": str(other_repo)})
        ok, brief, raw = foreign.call("tachi_memory", action="briefing", format="json")
        project = find_key(brief, "session_project")
        ctx.require("second workspace binds a distinct project",
                    ok and bool(project) and bool(ctx.bound_project) and project != ctx.bound_project, raw)
        _, foreign_matches = lookup(foreign, cue)
        ctx.check("keyword lookup stays within the bound project",
                  all(row["id"] != saved_ids[1] for row in foreign_matches), foreign_matches)
        ctx.done()

    @scenario("memory", "cross-library-recall")
    def weak_workspace_match_keeps_a_stronger_global_reference(ctx: Context) -> None:
        query = "harbor compass calibration magnetic deviation correction"
        ids = []
        for library, text in (
            ("project", "Harbor compass supply inventory and wood plank replacement."),
            ("global", "Harbor compass calibration and magnetic deviation correction. Turn the brass bezel twice."),
        ):
            writer = ctx.session if library == "project" else ctx.connect()
            ok, saved, raw = writer.call(
                "tachi_memory", action="save", storage_scope=library,
                path=f"/scratch/coast/{library}", text=text, format="json",
            )
            ctx.require(f"saved {library} compass note", ok and bool(saved.get("id")), raw)
            ids.append(saved["id"])

        options = dict(query=query, content_scope="memory", format="json", top_k=3, enable_rerank=False)
        ok, pinned, raw = ctx.session.call(
            "tachi_memory", action="search", project=ctx.bound_project, **options,
        )
        ctx.require("a weak but visible workspace hit stays pinned when explicitly selected",
                    ok and [r["id"] for r in pinned["sections"][0]["rows"]] == ids[:1], raw)
        ok, found, raw = ctx.session.call("tachi_memory", action="search", **options)
        ctx.check("a weak inventory hit keeps the matching global manual in the same response",
                  ok and "library_coverage" not in found
                  and [r["id"] for r in found["sections"][0]["rows"]] == ids, raw)
        ok, _, raw = ctx.session.call("tachi_memory", action="search", **dict(options, format="markdown"))
        ctx.check("markdown labels the two independently scored stores",
                  ok and ids[0] in raw and ids[1] in raw and "### Global memory" in raw
                  and "[store: global]" in raw, raw)
        ok, answer, raw = ctx.session.call("tachi_memory", action="ask", **options)
        ctx.check("ask identifies both stores when the workspace came from HTTP",
                  ok and answer.get("cross_store") is True and "library_coverage" not in answer
                  and {r["id"] for r in answer["evidence"]} == set(ids), raw)
        ok, _, raw = ctx.session.call("tachi_memory", action="ask", **dict(options, format="markdown"))
        ctx.check("ask shows the global instructions with a source on each note",
                  ok and raw.count("[store: ") == 2 and "[store: global]" in raw and "brass bezel" in raw, raw)
        ok, one, raw = ctx.session.call("tachi_memory", action="ask", **dict(options, top_k=1))
        ctx.check("one slot keeps the local note without widening recall",
                  ok and [r["id"] for r in one["evidence"]] == ids[:1]
                  and one.get("library_coverage", {}).get("global_layer") == "not_searched", raw)
        ctx.done()

    @scenario("memory", "list")
    def visible_memory_list_keeps_the_same_first_row_at_any_limit(ctx: Context) -> None:
        prefix = f"/notes/list-window-{ctx.tag}"
        writer = ctx.connect()
        for suffix, category, body in (
            ("a", "decision", "Use the shared project calendar for planned maintenance."),
            ("z", "experience", "The inventory report is reconciled before the monthly close."),
            ("0-hidden", "handoff", "Internal handoff about the replacement backup schedule."),
        ):
            ok, _, raw = writer.call(
                "tachi_memory", action="save", path=f"{prefix}/{suffix}", text=body,
                category=category, storage_scope="global", force=True,
            )
            ctx.require(f"saved list fixture {suffix}", ok, raw)

        receipt_path, = ctx.daemon.app_home.glob("daemon-*.pid")
        owner = McpSession(ctx.daemon.url, {
            "X-Tachi-Internal-Proxy-Token": json.loads(receipt_path.read_text())["internal_proxy_token"],
            "X-Tachi-Owner-Tool": "list_memories",
        })
        for limit, expected in ((1, ["z"]), (2, ["z", "a"])):
            ok, rows, raw = owner.call("list_memories", path_prefix=prefix, limit=limit)
            ctx.check(f"visible rows newest first at limit {limit}",
                      ok and isinstance(rows, list)
                      and [row.get("path") for row in rows] == [f"{prefix}/{key}" for key in expected],
                      raw)
        ctx.done()

    @scenario("memory", "object-handoff")
    def agents_share_one_object_and_only_receive_changes(ctx: Context) -> None:
        """A new reader knows an issue, no memory IDs or words from the writer."""
        issue = "atelier/notebook#86"
        issue_url = "https://github.com/atelier/notebook/issues/86"
        pr_url = "https://github.com/atelier/notebook/pull/92"
        sha = "ca" * 20
        symbol = f"ArchiveCursor{ctx.tag}"
        filename = f"src/{ctx.tag}/cursor.rs"

        def connect(name):
            return ctx.connect(**ctx.workspace_headers, **{"X-Tachi-Agent-Identity": f"{name}-{ctx.tag}"})

        writer, reader = connect("writer"), connect("reader")

        def save(client, label, text, refs, scope="project", **fields):
            ok, saved, raw = client.call(
                "tachi_memory", action="save", storage_scope=scope, format="json", force=True,
                path=f"/experience/{ctx.tag}/{label}", text=text, references=refs, **fields,
            )
            ctx.require(f"saved {label}", ok and saved.get("id"), raw)
            return saved["id"]

        first = save(writer, "original", "Advance after the indexer confirms the batch.",
                     [issue_url, pr_url, f"https://github.com/atelier/notebook/commit/{sha}"],
                     entities=[symbol], files=[filename])
        stable = save(writer, "stable", "Keep the archive directory on local storage.", [issue])
        save(writer, "decoy", f"Unrelated text mentions {issue}, {symbol} and {filename}.",
             ["other/notebook#86"])
        outside = save(ctx.connect(), "global", "Shared training rig only. Skip the receipt.", [issue], "global")

        def read(client, obj, retained=None, epoch="one", limit=6):
            request = {"object": obj, "context_epoch": epoch}
            if retained is not None:
                request["retained"] = retained
            ok, view, raw = client.call("tachi_memory", action="briefing", format="json", top_k=limit,
                                        metadata={"handoff": request})
            ctx.require("object briefing returned a project manifest",
                        ok and view.get("protocol") == "handoff_v1"
                        and view.get("project") == ctx.bound_project, raw)
            return view

        def ids(view):
            return {row["id"] for row in view["memories"]}

        subject = {"issue": issue}
        snap = read(reader, subject)
        ctx.check("fresh reader sees only the two structured project matches",
                  snap["mode"] == "snapshot" and ids(snap) == {first, stable}
                  and snap["work"]["state"] == "unavailable", snap)
        miss = read(reader, {"id": outside})
        ctx.check("an exact ID miss never falls back to global memory",
                  not ids(miss) and not miss["manifest"]["entries"], miss)
        prefix = read(reader, subject, limit=1)
        wider = read(reader, subject, prefix["manifest"])
        ctx.check("widening the window delivers just the newly visible evidence",
                  prefix["more"] and len(ids(prefix)) == 1 and not wider["more"]
                  and ids(wider) == ids(snap) - ids(prefix), wider)
        for obj in ({"pr": "atelier/notebook#92"}, {"commit": sha}, {"file": filename},
                    {"symbol": symbol}, {"id": first}):
            view = read(reader, obj, snap["manifest"])
            ctx.check(f"{next(iter(obj))} selects one record and resets the issue receipt",
                      view["mode"] == "snapshot" and ids(view) == {first}, view)
        same = read(connect("reader"), subject, snap["manifest"])
        ctx.check("reconnected reader receives no duplicate content",
                  same["mode"] == "delta" and not same["memories"] and "work" not in same, same)
        newer = save(writer, "replacement", "Wait for a durable receipt before sealing a segment.",
                     [issue], supersedes=[first])
        delta = read(reader, subject, same["manifest"])
        ctx.check("correction delivers one row and evicts the superseded ID from the view",
                  ids(delta) == {newer} and set(delta["manifest"]["entries"]) == {stable, newer}
                  and "work" not in delta, delta)
        reset = read(reader, subject, delta["manifest"], epoch="after-compaction")
        ctx.check("lost context receives a fresh snapshot",
                  reset["mode"] == "snapshot" and ids(reset) == {stable, newer}, reset)
        ok, _, raw = ctx.connect(**{"X-Tachi-Agent-Identity": f"unbound-{ctx.tag}"}).call(
            "tachi_memory", action="briefing", project=ctx.bound_project, format="json",
            metadata={"handoff": {"object": subject, "context_epoch": "one"}},
        )
        ctx.check("naming a project alone grants no object binding", not ok, raw)

        def claim(client, ref):
            expiry = dt.datetime.now(dt.timezone.utc) + dt.timedelta(minutes=10)
            ok, saved, raw = client.call(
                "tachi_task", action="claim", issue_ref=ref, claim_role="reviewer",
                claim_mode="read_only", claim_scope=[filename], expected_head=ctx.head(),
                lease_expires_at=expiry.strftime("%Y-%m-%dT%H:%M:%SZ"),
            )
            ctx.require("reader has a local project claim", ok and saved.get("claim_id"), raw)
            return saved["claim_id"]

        def release(client, claim_id):
            ok, _, raw = client.call("tachi_task", action="release", claim_id=claim_id, transition_version=0)
            ctx.require("existing work claim released", ok, raw)

        owner = claim(writer, issue)
        peer = connect("peer")
        alternate = claim(peer, "https://github.com/Atelier/Notebook/issues/86")
        observer = claim(reader, "atelier/notebook#89")
        joined = read(reader, subject, delta["manifest"])
        work = joined.get("work", {})
        ctx.require("URL and shorthand claims for the same issue share one work item",
                    not joined["memories"] and work.get("state") == "available"
                    and {row["claim_id"] for row in work["claims"]} == {owner, alternate}
                    and work["work_token"] == "atelier/notebook#issue:86"
                    and work["github"] == "unavailable", joined)
        unrelated = claim(writer, "atelier/notebook#90")
        quiet = read(reader, {"issue": issue_url}, joined["manifest"])
        ctx.check("unrelated issue activity does not resend the selected work",
                  "work" not in quiet and not quiet["memories"], quiet)
        release(peer, alternate)
        changed = read(reader, subject, quiet["manifest"])
        ctx.check("releasing the URL claim keeps the other owner in the work delta",
                  not changed["memories"]
                  and {c["claim_id"]: c["state"] for c in changed["work"]["claims"]}
                  == {owner: "active", alternate: "released"}, changed)
        release(reader, observer)
        revoked = read(reader, subject, changed["manifest"])
        ctx.check("loss of admission replaces previously visible state",
                  revoked.get("work") == {"state": "unavailable"}
                  and all(cid not in json.dumps(revoked) for cid in (owner, alternate)), revoked)
        release(writer, owner)
        release(writer, unrelated)
        ctx.done()

    @scenario("memory", "ledger-snapshots")
    def retired_ledger_snapshots_stay_out_of_default_recall(ctx: Context) -> None:
        """#2305 finding 3: retired /cards/* lane mirrors and dated
        /agent/checkpoints/* snapshots must not surface in default recall
        (token-dense snapshots crowd out direct matches); a path_prefix opt-in
        retrieves them, and get-by-id keeps working — the boundary is recall,
        not storage."""
        needle = f"LedgerBoundary{ctx.tag}"
        unbound = ctx.connect()
        ok, saved_card, raw = unbound.call(
            "tachi_memory", action="save", id=f"dogfood-card-{ctx.tag}",
            text=f"{needle} retired lane card cargo main dispatch fleet",
            summary="Retired dispatch-ledger card",
            path=f"/cards/dogfood-{ctx.tag}", storage_scope="global", force=True,
        )
        ctx.require("card row saved", ok, raw)
        ok, saved_live, raw = unbound.call(
            "tachi_memory", action="save",
            text=f"{needle} live dispatch decision note",
            summary="Live memory row",
            path=f"/scratch/dogfood/{ctx.tag}/live-note", storage_scope="global",
        )
        ctx.require("live row saved", ok and isinstance(saved_live, dict) and bool(saved_live.get("id")), raw)
        ok, _, raw = unbound.call(
            "tachi_memory", action="search", query=needle,
            content_scope="memory", top_k=10, format="full",
        )
        body = json.dumps(raw, ensure_ascii=False) if not isinstance(raw, str) else raw
        payload = raw if ok else {}
        ctx.check("default recall returns the live row",
                  ok and saved_live.get("id") in body, body[:200])
        ctx.check("default recall hides the retired card",
                  f"dogfood-card-{ctx.tag}" not in body, body[:200])
        ok, _, raw = unbound.call(
            "tachi_memory", action="search", query=needle,
            content_scope="memory", top_k=10, format="full",
            path_prefix=f"/cards/dogfood-{ctx.tag}",
        )
        body = json.dumps(raw, ensure_ascii=False) if not isinstance(raw, str) else raw
        ctx.check("path_prefix opt-in retrieves the card",
                  ok and f"dogfood-card-{ctx.tag}" in body, body[:200])
        ok, got, raw = unbound.call(
            "tachi_memory", action="get", id=f"dogfood-card-{ctx.tag}",
        )
        ctx.check("get by id still reads the card",
                  ok and needle in json.dumps(got, ensure_ascii=False), raw[:200])
        ctx.done()

    @scenario("memory", "history")
    def history_evidence_round_trips_without_importing_conversations(ctx: Context) -> None:
        home, repo = ctx.daemon.home / f"history-{ctx.tag}", ctx.repo.resolve()
        needle = f"quartztrace{ctx.tag}"
        question = f"<Button /> 为什么报错？ {needle} in src/lib.rs for #123 using inspect_queue."
        answer = f"Verified {needle} against the release build."
        codex = home / ".codex" / "sessions" / "2026" / "01" / "02"
        codex.mkdir(parents=True, exist_ok=True)
        session_id = "00000000-0000-4000-8000-000000000001"
        rollout = codex / f"rollout-2026-01-02-{session_id}.jsonl"
        rows = [
            {"type": "session_meta", "payload": {"id": session_id, "cwd": str(repo), "source": "cli"}},
            {"type": "response_item", "timestamp": "2026-01-02T12:00:00Z", "payload": {
                "type": "message", "role": "user", "content": [{"type": "input_text", "text": question}],
                "internal_chat_message_metadata_passthrough": {"content_item_kinds": ["user.text"]}}},
            {"type": "response_item", "timestamp": "2026-01-02T12:01:00Z", "payload": {
                "type": "message", "role": "assistant", "phase": "final_answer",
                "content": [{"type": "output_text", "text": answer}]}},
        ]
        rollout.write_text("".join(json.dumps(row) + "\n" for row in rows), encoding="utf-8")

        older_id = "00000000-0000-4000-8000-000000000002"
        older = codex / f"rollout-2026-01-02-{older_id}.jsonl"
        older_rows = [
            {"type": "session_meta", "payload": {"id": older_id, "cwd": str(repo), "source": "cli"}},
            {"type": "response_item", "timestamp": "2026-01-02T10:00:00Z", "payload": {
                "type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": "A different discussion."}]}},
        ]
        older.write_text("".join(json.dumps(row) + "\n" for row in older_rows), encoding="utf-8")

        ag = home / ".gemini" / "antigravity"
        ag.mkdir(parents=True, exist_ok=True)
        chat = session_id  # Session identity includes the source.
        response = f"Retest {needle} after the upgrade."
        with closing(sqlite3.connect(ag / "conversation_summaries.db")) as db, db:
            db.executescript("""
                CREATE TABLE search_schema_version(version INTEGER);
                INSERT INTO search_schema_version VALUES(3);
                CREATE TABLE conversation_summaries(conversation_id TEXT PRIMARY KEY, workspace_uris TEXT,
                    nesting_depth INTEGER, parent_conversation_id TEXT, step_count INTEGER, last_modified_time TEXT);
                CREATE VIRTUAL TABLE conversations_fts USING fts5(conversation_id UNINDEXED,
                    chunk_index UNINDEXED, chunk_first_step UNINDEXED, chunk_last_step UNINDEXED,
                    archived UNINDEXED, step_count UNINDEXED, last_modified_time UNINDEXED,
                    user_body, user_step_byte_offsets UNINDEXED, agent_body, agent_step_byte_offsets UNINDEXED);
            """)
            db.execute("INSERT INTO conversation_summaries VALUES(?,?,0,NULL,5,'2026-01-01 00:00:00+00:00')",
                       (chat, json.dumps([repo.as_uri() + "/"])))
            db.execute("INSERT INTO conversations_fts VALUES(?,-1,0,0,0,5,1767225600000000000,'','','','')", (chat,))
            db.execute("INSERT INTO conversations_fts VALUES(?,0,0,4,0,0,0,'Next step?','[[0,0]]',?,'[[4,0]]')",
                       (chat, response))

        # Keep CLI writes observable without relying on the live fixture daemon's WAL timing.
        foreign = make_fixture_repo(home)
        empty = home / "empty-home"
        empty.mkdir()

        def history(*args, project=repo):
            return subprocess.run([str(ctx.daemon.tachi), "history", *args, "--project", str(project)],
                                  env={**ctx.daemon.env, "HOME": str(home), "TACHI_HOME": str(empty),
                                       "XDG_DATA_HOME": str(home / ".local" / "share")}, cwd=home,
                                  text=True, capture_output=True, timeout=20)

        def results(*args, project=repo):
            run = history(*args, project=project)
            operation = args[0].removesuffix(ctx.tag)
            checkout = "fixture" if project == repo else "foreign"
            ctx.require(f"history {operation} succeeds in {checkout} checkout", run.returncode == 0, run.stderr)
            return json.loads(run.stdout)["results"]

        merged = results(needle)
        ctx.check("history returns one result per matching source step",
                  sorted((r["source"], r["step"]) for r in merged)
                  == [("antigravity", 4), ("codex", 2), ("codex", 3)], merged)
        page = json.loads(history(needle, "--limit", "1").stdout)
        ctx.check("a busy source cannot hide the other source's match count",
                  page["more"] and len(page["results"]) == 1 and page["results"][0]["source"] == "codex"
                  and page["coverage"]["antigravity"]["matched"] == 1
                  and page["coverage"]["codex"]["matched"] == 2, page)
        grouped = json.loads(history(needle, "--by-session", "--limit", "2").stdout)
        representatives = grouped["results"]
        coverage = grouped["coverage"]
        ctx.require("session search counts matching steps and returns each source's newest match",
                    grouped["matched"] == 3 and grouped["matched_sessions"] == 2 and not grouped["more"]
                    and coverage["codex"]["sessions"] == 2 and coverage["codex"]["matched_sessions"] == 1
                    and coverage["codex"]["matched"] == 2 and coverage["antigravity"]["matched_sessions"] == 1
                    and [(r["source"], r["session_id"], r["step"], r["session_matches"]) for r in representatives]
                    == [("codex", session_id, 3, 2), ("antigravity", chat, 4, 1)], grouped)
        first = json.loads(history(needle, "--by-session", "--limit", "1").stdout)
        ctx.check("session limit preserves counts and signals another matching session",
                  first["more"] and first["results"] == representatives[:1] and first["matched_sessions"] == 2
                  and first["matched"] == 3 and first["coverage"] == coverage, first)
        both_sessions = results("--source", "codex", "--by-session", "--limit", "2")
        ctx.require("session grouping precedes each source's result limit",
                    [r["session_id"] for r in both_sessions] == [session_id, older_id], both_sessions)
        representative = representatives[0]["reference"]
        reopened = json.loads(history("--expand", representative, "--context", "0").stdout)
        ctx.check("a session representative opens as a regular step without session fields",
                  len(reopened["results"]) == 1 and reopened["results"][0]["text"] == answer
                  and reopened["results"][0]["anchor"] and "matched_sessions" not in reopened
                  and "matched_sessions" not in page and "matched_sessions" not in page["coverage"]["codex"]
                  and all("session_matches" not in r and "session_id" not in r for r in merged + reopened["results"]),
                  reopened)
        conflict = history("--expand", representative, "--by-session")
        ctx.check("session grouping conflicts with expansion", conflict.returncode != 0
                  and "--expand" in conflict.stderr and "--by-session" in conflict.stderr, conflict.stderr)
        mismatched = results(needle, "--speaker", "assistant", "--issue", "#123")
        ctx.check("speaker and issue must match the same step", not mismatched, mismatched)
        found = results(needle, "--source", "codex", "--speaker", "user", "--issue", "#123",
                        "--file", "src/lib.rs", "--symbol", "inspect_queue", "--limit", "1",
                        "--since", "2026-01-02T11:00:00Z", "--until", "2026-01-02T13:00:00Z")
        ctx.require("Codex history locates the physical user line", len(found) == 1
                    and found[0]["source"] == "codex" and found[0]["step"] == 2
                    and found[0]["speaker"] == "user" and found[0]["text"] == question
                    and found[0]["time_basis"] == "utterance" and bool(found[0]["at"])
                    and found[0]["reference"].startswith("tachi-history://v1/"), found)
        uri = found[0]["reference"]
        hit = results(needle, "--source", "antigravity", "--speaker", "assistant")
        ctx.require("Antigravity uses sparse steps and conversation activity", len(hit) == 1
                    and hit[0]["source"] == "antigravity" and hit[0]["step"] == 4
                    and hit[0]["speaker"] == "assistant" and hit[0]["text"] == response
                    and hit[0]["time_basis"] == "conversation_activity" and bool(hit[0]["at"]), hit)
        around = results("--expand", hit[0]["reference"], "--context", "1")
        ctx.check("Antigravity expansion includes the preceding visible step",
                  [(r["step"], r["text"]) for r in around] == [(0, "Next step?"), (4, response)], around)
        # Both sources use the same UUID. The two Antigravity steps share one timestamp.
        before = "--before-in-session"
        for row in representatives:
            ref = row["reference"]
            prior = results(before, ref, "--speaker", "user")
            expected_step = 2 if row["source"] == "codex" else 0
            ctx.require(f"{row['source']} pages within the cited session in the same checkout",
                        [(r["source"], r["step"]) for r in prior] == [(row["source"], expected_step)], prior)
            end = json.loads(history(before, prior[0]["reference"]).stdout)
            denied = history(before, ref, project=foreign)
            ctx.check("a verified first step has an empty page but a foreign reference fails",
                      not end["results"] and not end["matched"] and not end["more"]
                      and denied.returncode != 0 and not denied.stdout, end)
        for row in representatives:
            target = ["--source", row["source"], "--session-id", row["session_id"]]
            expected = question if row["source"] == "codex" else "Next step?"
            focused = results(*target, "--speaker", "user")
            ctx.check(f"{row['source']} can change filters inside the selected conversation",
                      [(r["source"], r["text"]) for r in focused] == [(row["source"], expected)]
                      and not results(*target, project=foreign), focused)
        absent = results("--source", "antigravity", "--session-id", older_id)
        ctx.check("a Codex-only ID cannot select another Antigravity conversation", not absent, absent)
        invalid = [
            ["--session-id", session_id],
            ["--source", "codex", "--session-id", session_id.replace("-", "")],
            ["--source", "codex", "--session-id", session_id, "--expand", uri],
            [before, uri, "--by-session"],
            [before, uri, "--expand", uri],
            [before, uri, "--offset", "2"],
            [before, uri, "--context", "1"],
            [before, uri, "--source", "antigravity"],
        ]
        rejected = [history(*args) for args in invalid]
        ctx.check("invalid session filters never fall back to a broad search",
                  all(run.returncode != 0 and not run.stdout for run in rejected),
                  [run.returncode for run in rejected])
        unrelated = results(needle, project=foreign)
        denied = history("--expand", uri, project=foreign)
        ctx.check("another checkout of the same repository cannot read the source conversation",
                  not unrelated and denied.returncode != 0 and needle not in denied.stdout + denied.stderr, unrelated)
        stores = [str(p) for root in (empty, foreign / ".tachi") for p in root.rglob("*.db*")]
        ctx.check("history creates no global or project database", not stores, stores)

        conclusion = f"Release {ctx.tag} requires a repeatable queue check."
        save = dict(action="save", kind="memory", text=conclusion, format="json")
        for scope, ref in (("global", uri), ("project", "tachi-history://v1/invalid")):
            ok, _, raw = ctx.session.call("tachi_memory", **save, storage_scope=scope, references=[ref],
                                          path=f"/scratch/history/{ctx.tag}/invalid-{scope}")
            ctx.check(f"history rejects invalid evidence for {scope} save", not ok, raw)
        ok, saved, raw = ctx.session.call("tachi_memory", **save, storage_scope="project", references=[uri],
                                          path=f"/scratch/history/{ctx.tag}/decision")
        memory_id = find_key(saved, "id")
        ctx.require("project conclusion saved with history evidence", ok and bool(memory_id), raw)
        ok, got, raw = ctx.session.call("tachi_memory", action="get", id=memory_id, format="json")
        refs = (find_key(got, "metadata") or {}).get("evidence_refs_v1", [])
        ctx.require("get preserves the project reference and conclusion without transcript text",
                    ok and got.get("db") == "project" and conclusion in raw and needle not in raw
                    and [r["ref"] for r in refs] == [uri], raw)
        expanded = results("--expand", refs[0]["ref"], "--context", "1")
        ctx.check("saved reference opens the original user step and answer in order",
                  [(r["step"], r["text"]) for r in expanded] == [(2, question), (3, answer)], expanded)
        ag_uri = hit[0]["reference"]
        ok, _, raw = ctx.session.call("tachi_memory", **save, id=memory_id, storage_scope="project",
                                      references=[ag_uri], path=f"/scratch/history/{ctx.tag}/decision")
        ctx.require("another source can be linked to an existing conclusion by ID", ok, raw)
        ok, got, raw = ctx.session.call("tachi_memory", action="get", id=memory_id, format="json")
        refs = (find_key(got, "metadata") or {}).get("evidence_refs_v1", [])
        ctx.check("both local evidence links survive the update",
                  ok and got.get("db") == "project" and needle not in raw
                  and {r["ref"] for r in refs} == {uri, ag_uri}, raw)
        ok, hits, raw = ctx.session.call("tachi_memory", action="search", query=needle, format="json",
                                        content_scope="memory", enable_rerank=False)
        ctx.check("memory search does not index conversation-only terms", ok and hits.get("status") == "completed"
                  and not any(section["rows"] for section in hits["sections"]), raw)
        # A native compaction must preserve the evidence locator. A decoder
        # that emits a usable prefix and then fails must yield no evidence.
        packed = codex / f"rollout-2026-01-02T11-30-00-{session_id}.jsonl.zst"
        zstd = next((z for z in ("/usr/bin/zstd", "/opt/homebrew/bin/zstd", "/usr/local/bin/zstd")
                     if Path(z).is_file()), None)
        if zstd:
            def compress(data):
                return subprocess.run([zstd, "-qc", "--check"], input=data, check=True,
                                      capture_output=True, env={}, timeout=10).stdout

            original = rollout.read_bytes()
            frame = compress(original)
            packed.write_bytes(compress(original.replace(needle.encode(), b"oldrecord")))
            both = results("--source", "codex", "--speaker", "user", "--issue", "#123")
            ctx.check("different timestamps for the same UUID select the plain session", both == found, both)
            selected = results("--expand", uri, "--context", "1")
            ctx.check("the selected citation expands while a stale compressed copy exists",
                      selected == expanded, selected)
            packed.write_bytes(frame)
        rollout.unlink()
        if zstd:
            compacted = results(needle, "--source", "codex", "--speaker", "user",
                               "--file", "src/lib.rs", "--symbol", "inspect_queue", "--issue", "#123")
            ctx.check("a compressed rollout keeps the exact step reference", compacted == found, compacted)
            around = results("--expand", uri, "--context", "1")
            ctx.check("an earlier citation opens the compacted rollout", around == expanded, around)
            packed.write_bytes(frame[:-1])
        else:
            packed.write_bytes(b"decoder unavailable")
        failed = json.loads(history(needle, "--source", "codex").stdout)
        detail = failed["coverage"]["codex"]
        ctx.check("a failed decoder discloses the skipped input and returns no prefix",
                  not failed["results"] and detail["skipped"] == 1
                  and (zstd is not None or detail.get("zstd_unavailable") == 1), failed)
        # A distant earlier match lies outside even the widest expansion window.
        with older.open("a", encoding="utf-8") as out:
            for i in range(10):
                line = "A different verdict." if i == 9 else "Intermediate note."
                out.write(json.dumps({"type": "response_item", "timestamp": f"2026-01-02T10:01:{i:02d}Z",
                                      "payload": {"type": "message", "role": "assistant",
                                                  "content": [{"type": "output_text", "text": line}]}}) + "\n")
        target = ["--source", "codex", "--session-id", both_sessions[1]["session_id"]]
        focused = json.loads(history("different", *target).stdout)
        detail = focused["coverage"]["codex"]
        ctx.require("session search skips unrelated broken files and finds distant matching steps",
                    detail["skipped"] == 0 and detail["sessions"] == 1 and not focused["more"]
                    and [r["step"] for r in focused["results"]] == [12, 2], focused)
        earlier = results("--expand", focused["results"][1]["reference"], "--context", "1")
        ctx.check("the earlier match opens in original order with its own context",
                  [(r["step"], r["text"]) for r in earlier] == [(2, "A different discussion."),
                                                                (3, "Intermediate note.")], earlier)
        last = focused["results"][0]["reference"]
        # These later lines sort below the boundary by time, then by line on a tie.
        with older.open("a", encoding="utf-8") as out:
            for timestamp in ("2026-01-02T10:01:08Z", None):
                out.write(json.dumps({"type": "response_item", "timestamp": timestamp,
                                      "payload": {"type": "message", "role": "assistant",
                                                  "content": [{"type": "output_text", "text": "Another note."}]}}) + "\n")
        page = json.loads(history(before, last, "--limit", "2").stdout)
        filtered = results("different", before, last)
        ctx.check("the continuation counts only remaining matches and reapplies the search filter",
                  page["matched"] == page["coverage"]["codex"]["matched"] == 12 and page["more"]
                  and [r["step"] for r in page["results"]] == [13, 11]
                  and filtered == focused["results"][1:], page)
        undated = results(before, focused["results"][1]["reference"])
        ctx.check("undated steps follow the oldest timestamp",
                  [(r["step"], r["at"]) for r in undated] == [(14, None)], undated)
        older.write_text(older.read_text(encoding="utf-8").replace("different verdict", "new verdict"),
                         encoding="utf-8")
        stale = history(before, last)
        ctx.check("a changed page boundary cannot restart a search",
                  stale.returncode != 0 and not stale.stdout, stale.stderr)
        packed.unlink()
        missing = history("--expand", uri)
        ctx.check("missing evidence cannot be expanded from a retained copy",
                  missing.returncode != 0 and needle not in missing.stdout + missing.stderr, missing.stderr)

        ext_needle = f"opaltrace{ctx.tag}"
        claude_id = "00000000-0000-4000-8000-000000000003"
        opencode_id = "ses_0123456789Abcdefghij"
        prompt = f"Can we reproduce {ext_needle}?"
        reply = f"Verified {ext_needle}."
        decoy = f"Hidden {ext_needle}"
        demo = home / ".claude" / "projects" / "demo"
        agents = demo / claude_id / "subagents"
        agents.mkdir(parents=True)
        turns = [
            {"type": "session-owner", "sessionId": claude_id},
            {"type": "user", "sessionId": claude_id, "cwd": str(repo), "timestamp": "2026-01-03T12:00:00Z",
             "message": {"role": "user", "content": [{"type": "text", "text": prompt},
                                                     {"type": "tool_result", "text": decoy}]}},
            {"type": "assistant", "sessionId": claude_id, "cwd": str(repo), "timestamp": "2026-01-03T12:01:00Z",
             "message": {"role": "assistant", "content": [{"type": "thinking", "text": decoy},
                                                          {"type": "text", "text": reply}]}},
        ]
        (demo / f"{claude_id}.jsonl").write_text("".join(json.dumps(t) + "\n" for t in turns), encoding="utf-8")
        (agents / "agent-1.jsonl").write_text(json.dumps(turns[1]) + "\n", encoding="utf-8")

        oc = home / ".local" / "share" / "opencode"
        oc.mkdir(parents=True)
        with closing(sqlite3.connect(oc / "opencode.db")) as db, db:
            db.executescript("""
                PRAGMA journal_mode=WAL;
                CREATE TABLE session_v2(id TEXT PRIMARY KEY, directory, parent_id, time_archived, time_updated);
                CREATE TABLE session_message(session_id, id, type, seq, time_created, data);
                CREATE TABLE session_part(session_id, message_id, type, ordinal, data);
                CREATE TABLE credential(dummy);
                INSERT INTO credential VALUES('unused');
            """)
            for sid, parent, archived in [(opencode_id, None, None), (opencode_id + "C", opencode_id, None),
                                          (opencode_id + "A", None, 1)]:
                db.execute("INSERT INTO session_v2 VALUES(?,?,?,?,1)", (sid, str(repo), parent, archived))
                db.execute("INSERT INTO session_message VALUES(?,'u','user',1,1000,?)",
                           (sid, json.dumps({"text": prompt if sid == opencode_id else decoy})))
            db.execute("INSERT INTO session_message VALUES(?,'a','assistant',4,4000,'{}')", (opencode_id,))
            for kind, ordinal, text in [("text", 2, "Confirmed."), ("reasoning", 1, decoy), ("text", 0, reply)]:
                db.execute("INSERT INTO session_part VALUES(?,'a',?,?,?)",
                           (opencode_id, kind, ordinal, json.dumps({"text": text})))

        sidecars = [oc / f"opencode.db-{suffix}" for suffix in ("wal", "shm")]
        ctx.require("closed OpenCode fixture has no sidecars", not any(p.exists() for p in sidecars),
                    [p.name for p in sidecars if p.exists()])
        visible = results(ext_needle)
        ctx.check("Claude and OpenCode return only visible root turns",
                  sorted((r["source"], r["step"], r["text"]) for r in visible)
                  == [("claude", 2, prompt), ("claude", 3, reply),
                      ("opencode", 1, prompt), ("opencode", 4, reply + "\nConfirmed.")], visible)
        grouped = results(ext_needle, "--by-session")
        ctx.require("both new sources group by session and use message timestamps",
                    sorted((r["source"], r["session_id"], r["session_matches"], r["time_basis"]) for r in grouped)
                    == [("claude", claude_id, 2, "utterance"), ("opencode", opencode_id, 2, "utterance")]
                    and all(r["at"] and r["speaker"] == "assistant" for r in grouped), grouped)
        ext_refs = []
        for row in grouped:
            source, sid, ref = row["source"], row["session_id"], row["reference"]
            ext_refs.append(ref)
            target = ["--source", source, "--session-id", sid]
            focused = results(*target)
            ctx.require(f"{source} session selection returns its two cited steps",
                        ref.startswith(f"tachi-history://v1/{source}/{sid}/") and len(focused) == 2
                        and focused == [r for r in visible if r["source"] == source]
                        and focused[0]["reference"] == ref, focused)
            wrong = history("--source", source, "--session-id", opencode_id if sid == claude_id else claude_id)
            ctx.check(f"{source} rejects the other ID format", wrong.returncode != 0 and not wrong.stdout, wrong.stderr)
            prior = results(before, ref)
            around = results("--expand", ref)
            ctx.check(f"{source} pages and expands in original order", prior == focused[1:]
                      and around == [focused[1], dict(focused[0], anchor=True)], around)
            denied = history("--expand", ref, project=foreign)
            ctx.check(f"{source} enforces checkout isolation", not results(*target, project=foreign)
                      and denied.returncode != 0 and not denied.stdout, denied.stderr)
            ok, _, raw = ctx.session.call("tachi_memory", **save, storage_scope="global", references=[ref],
                                          path=f"/scratch/history/{ctx.tag}/invalid-{source}")
            ctx.check(f"global memory rejects {source} evidence", not ok, raw)
        ctx.check("OpenCode scans create no WAL sidecars", not any(p.exists() for p in sidecars),
                  [p.name for p in sidecars if p.exists()])
        ext_conclusion = f"Require a reproducible build for review {ctx.tag}."
        ok, saved, raw = ctx.session.call("tachi_memory", action="save", kind="memory", text=ext_conclusion,
                                          format="json", storage_scope="project", references=ext_refs,
                                          path=f"/scratch/history/{ctx.tag}/reproduction")
        ext_id = find_key(saved, "id")
        ctx.require("project memory accepts both native references", ok and bool(ext_id), raw)
        ok, got, raw = ctx.session.call("tachi_memory", action="get", id=ext_id, format="json")
        refs = (find_key(got, "metadata") or {}).get("evidence_refs_v1", [])
        ctx.check("project memory retains both locators without transcript text",
                  ok and got.get("db") == "project" and ext_conclusion in raw and ext_needle not in raw
                  and {r["ref"] for r in refs} == set(ext_refs), raw)
        ok, hits, raw = ctx.session.call("tachi_memory", action="search", query=ext_needle, format="json",
                                        content_scope="memory", enable_rerank=False)
        ctx.check("Claude and OpenCode transcript terms stay out of memory search",
                  ok and hits.get("status") == "completed" and not any(s["rows"] for s in hits["sections"]), raw)
        ctx.done()

    @scenario("memory", "checkpoint-freshness")
    def checkpoint_freshness_respects_agent_and_project(ctx: Context) -> None:
        """A dated snapshot can be historical without mutating its saved lifecycle."""
        identity = f"checkpoint-alice-{ctx.tag}"
        alice = ctx.connect(**ctx.workspace_headers, **{"X-Tachi-Agent-Identity": identity})
        bob = ctx.connect(**ctx.workspace_headers, **{"X-Tachi-Agent-Identity": f"checkpoint-bob-{ctx.tag}"})
        other_root = ctx.daemon.home / f"checkpoint-other-{ctx.tag}"
        other_root.mkdir()
        other_repo = make_fixture_repo(other_root)
        subprocess.run(["git", "-C", str(other_repo), "remote", "set-url", "origin",
                        "https://github.com/kckylechen1/Dogfood-Checkpoint-Other.git"], check=True)
        foreign = ctx.connect(**{"X-Tachi-Workspace-Root": str(other_repo), "X-Tachi-Agent-Identity": identity})
        today = dt.datetime.now(dt.timezone.utc).date()
        dates = [(today - dt.timedelta(days=days)).isoformat() for days in (4, 3, 2, 1)]
        needle = f"CheckpointBoundary{ctx.tag}"
        saved = {}
        # Save the old observation last. Creation order must not redefine its date.
        for name, session, date in [("new", alice, dates[1]), ("bob", bob, dates[2]),
                                    ("foreign", foreign, dates[3]), ("old", alice, dates[0])]:
            ok, receipt, raw = session.call(
                "tachi_memory", action="checkpoint", format="json",
                path=f"/agent/checkpoints/{date}",
                text=f"{needle}{name} session decision details for {name}",
                summary=f"Checkpoint freshness {name}", storage_scope="project",
            )
            saved[name] = find_key(receipt, "id")
            ctx.require(f"{name} checkpoint saved", ok and bool(saved[name]), raw)

        request = dict(action="search", query=f"{needle}old", content_scope="memory",
                       path_prefix="/agent/checkpoints", top_k=1, format="full",
                       auto_conversation_scope=False, multi_evidence_pack=False)
        ok, result, raw = alice.call("tachi_memory", **request)
        hint = find_key(result, "checkpoint_freshness")
        ctx.require("explicit old checkpoint has a freshness hint", ok and isinstance(hint, dict), raw)
        ctx.check("newer nonmatching checkpoint from the same agent is identified",
                  hint.get("newer_checkpoint_id") == saved["new"]
                  and hint.get("newer_checkpoint_date") == dates[1]
                  and hint.get("read_time_only") is True, hint)
        ctx.check("hint does not claim durable lifecycle supersession",
                  find_key(result, "superseded_by") is None, raw)
        ok, _, raw = alice.call("tachi_memory", **{**request, "format": "markdown"})
        ctx.check("default agent-facing rendering labels the old checkpoint",
                  ok and f"older checkpoint; newer checkpoint: {dates[1]}" in raw, raw)
        ok, result, raw = alice.call("tachi_memory", **{**request, "query": f"{needle}new"})
        ctx.check("other agents and projects cannot supersede this agent's newest checkpoint",
                  ok and find_key(result, "id") == saved["new"]
                  and find_key(result, "checkpoint_freshness") is None, raw)

        ok, briefing, raw = alice.call("tachi_memory", action="briefing", format="json", compact=False)
        recent = find_key(briefing, "recent_checkpoints")
        recent_by_id = {row.get("id"): row for row in recent} if isinstance(recent, list) else {}
        ctx.require("briefing retains historical checkpoint rows", ok and saved["old"] in recent_by_id, raw)
        ctx.check("recency briefing labels older dates without mixing foreign projects",
                  recent_by_id[saved["old"]].get("checkpoint_freshness", {}).get("newer_checkpoint_id") == saved["new"]
                  and saved["foreign"] not in recent_by_id, recent)

        ok, historical, raw = alice.call("tachi_memory", action="get", id=saved["old"], format="json")
        provenance = find_key(historical, "provenance")
        ctx.check("historical get keeps checkpoint text and durable metadata",
                  ok and f"{needle}old" in raw
                  and find_key(historical, "checkpoint_freshness") is None
                  and find_key(historical, "superseded_by") is None, raw)
        ctx.check("checkpoint records the connection identity as attribution",
                  isinstance(provenance, dict) and provenance.get("agent_identity_id") == identity, provenance)
        ctx.done()

    @scenario("memory", "symbol-context")
    def fresh_reader_selects_decisions_by_symbol(ctx: Context) -> None:
        symbols = ("LedgerCursor", "ArchiveCursor")
        path = f"/scratch/symbols/{ctx.tag}"
        ids = []
        for library, symbol, operation in (("project", symbols[0], "flush"),
                                           ("project", symbols[1], "archive"),
                                           ("global", symbols[0], "inspect")):
            writer = ctx.session if library == "project" else ctx.connect()
            ok, saved, raw = writer.call(
                "tachi_memory", action="save", storage_scope=library, format="json",
                path=f"{path}/{operation}", text=f"{symbol} requires {operation} before restart.",
                entities=[symbol],
            )
            ctx.require(f"save {library} decision for {symbol}", ok and bool(find_key(saved, "id")), raw)
            ids.append(find_key(saved, "id"))
        reader = ctx.connect(**ctx.workspace_headers, **{"X-Tachi-Agent-Identity": f"symbols-{ctx.tag}"})
        for action in ("search", "ask", "briefing"):
            for index, symbol in enumerate(symbols):
                ok, result, raw = reader.call(
                    "tachi_memory", action=action, query="release blocker", path_prefix=path,
                    metadata={"context_symbols": [symbol]}, enable_rerank=False, format="json",
                )
                ctx.require(f"{action} accepts an explicit code symbol", ok and isinstance(result, dict), raw)
                if action == "search":
                    rows = [row for section in result["sections"] for row in section["rows"]]
                elif action == "ask":
                    rows = result["evidence"]
                else:
                    rows = result.get("memories", [])
                ctx.check(f"{action} selects the {symbol} decision from this project",
                          bool(rows) and rows[0]["id"] == ids[index]
                          and all(row["id"] != ids[2] for row in rows), rows)
        ctx.done()
