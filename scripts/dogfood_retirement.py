"""HTTP coverage for retiring server-authored advice while retaining evidence."""

from __future__ import annotations

import json
import sqlite3
import tempfile
import threading
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from dogfood_retirement_history import register_scenarios as register_history
from dogfood_retirement_jobs import register_scenarios as register_jobs


def register_scenarios(scenario, Daemon, McpSession, free_port, find_key, fixture_connection):
    def owner(daemon, tool):
        for path in daemon.app_home.glob("daemon-*.pid"):
            receipt = json.loads(path.read_text())
            if (daemon.process is not None and receipt.get("pid") == daemon.process.pid
                    and receipt.get("url") == daemon.url):
                token = receipt.get("internal_proxy_token")
                if isinstance(token, str) and token:
                    return McpSession(daemon.url, {
                        "X-Tachi-Owner-Tool": tool,
                        "X-Tachi-Internal-Proxy-Token": token,
                    })
        raise RuntimeError("owner receipt does not match the isolated fixture daemon")

    @scenario("continuity", "wiki")
    def pattern_review_points_to_a_callable_wiki_action(ctx):
        adapter = f"review-wiki-{ctx.tag}"
        events = owner(ctx.daemon, "tachi_event")
        for suffix in ("candidate", "seen", "hit"):
            ok, _, raw = events.call(
                "tachi_event", action="emit", id=f"{adapter}-{suffix}",
                source_repo="tachi-dogfood", adapter=adapter, domain="agent_os",
                event_type=f"pattern.{suffix}", authority="collect_only",
                projection_hints=["pattern"],
                payload={"pattern_key": adapter, "summary": "Review a proposed Wiki draft",
                         "text": "Review before publishing this observation."},
            )
            ctx.require(f"pattern {suffix} recorded", ok, raw)
        ok, result, raw = events.call("tachi_event", action="project", adapter=adapter,
                                      projection_hints=["pattern"])
        candidates = result.get("promotion_candidates", []) if isinstance(result, dict) else []
        ctx.require("projection returned one candidate", ok and len(candidates) == 1, raw)
        review = candidates[0]["review_artifacts"]
        draft = review["wiki_draft"]
        ctx.require("Wiki draft awaits review", review["auto_promote"] is False
                    and draft["review_status"] == "pending", draft)
        tool, action = draft.get("tool"), draft.get("action")
        ctx.check("draft identifies the Wiki write action",
                  (tool, action) == ("tachi_wiki", "write"), draft)
        body = "A reviewer supplied this Wiki draft body."
        wiki = owner(ctx.daemon, "tachi_wiki")
        args = {"title": draft["title"], "path": draft["path"], "text": body, "format": "json"}
        if action is not None:
            args["action"] = action
        ok, receipt, raw = wiki.call(tool, **args)
        entry_id = receipt.get("id") if isinstance(receipt, dict) else None
        ctx.check("reviewer's Wiki write returned an entry ID", ok and bool(entry_id), raw)
        locator = receipt.get("read") if isinstance(receipt, dict) else None
        if isinstance(locator, dict):
            ok, entry, raw = ctx.connect().call("tachi_memory", **locator, format="json")
        else:
            # Probe the draft path even when an older writer returned no receipt.
            ok, result, raw = wiki.call("tachi_wiki", action="read", path=draft["path"], format="json")
            entry = result.get("entry") if isinstance(result, dict) else None
        ctx.check("reviewed Wiki draft can be read back",
                  ok and isinstance(locator, dict) and bool(entry_id) and isinstance(entry, dict)
                  and entry.get("id") == entry_id and entry.get("path") == draft["path"]
                  and entry.get("text") == body, raw)
        ctx.done()

    @contextmanager
    def fixture(ctx, *, reported_models=(), **overrides):
        requests = []

        class Provider(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_HEAD(self):
                self.send_response(200)
                self.send_header("Content-Length", "0")
                self.end_headers()

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", "0"))))
                requests.append((self.path, body))
                content = "[]" if self.path == "/extract" and not reported_models else json.dumps({
                    "risk": "low", "blocked": False, "findings": [], "reason": "fixture vote",
                })
                response = {
                    "id": "retirement-fixture", "object": "chat.completion",
                    "choices": [{"index": 0, "finish_reason": "stop",
                                 "message": {"role": "assistant", "content": content}}],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
                }
                index = len(requests) - 1
                if index < len(reported_models) and reported_models[index] is not None:
                    response["model"] = reported_models[index]
                encoded = json.dumps(response).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(encoded)))
                self.end_headers()
                self.wfile.write(encoded)

        with tempfile.TemporaryDirectory(prefix="retirement-", dir=ctx.daemon.home) as directory:
            daemon = Daemon(ctx.daemon.tachi, Path(directory), free_port())
            provider = ThreadingHTTPServer(("127.0.0.1", 0), Provider)
            thread = threading.Thread(target=provider.serve_forever, daemon=True)
            base = f"http://127.0.0.1:{provider.server_port}"
            daemon.env.update({
                "EXTRACT_BASE_URL": f"{base}/extract", "EXTRACT_MODEL": "retirement-fixture",
                "EXTRACT_API_KEY": "dogfood-synthetic-key",
                "REASONING_BASE_URL": f"{base}/reasoning", "REASONING_MODEL": "retirement-fixture",
                "REASONING_API_KEY": "dogfood-synthetic-key",
                "SKILL_SECURITY_SCAN_USE_LLM": "0", "TACHI_DISABLE_VECTOR_SWEEP": "1",
                "TACHI_RUN_ROOT": str(daemon.app_home / "runs"),
                **overrides,
            })
            try:
                thread.start()
                daemon.start()
                yield daemon, requests
            finally:
                daemon.stop()
                provider.shutdown()
                provider.server_close()
                thread.join(timeout=5)

    @scenario("retirement", "research-hub")
    def research_is_retired_and_hub_preserves_caller_descriptions(ctx):
        with fixture(ctx) as (daemon, requests):
            runs = daemon.app_home / "runs"
            legacy = runs / "research-legacy-dogfood" / "report.md"
            legacy.parent.mkdir(parents=True)
            legacy.write_text("Historical research evidence.\n")
            for label, session in (("host", McpSession(daemon.url)),
                                   ("owner", owner(daemon, "tachi_research"))):
                names = {tool["name"] for tool in session.list_tools()}
                ctx.require(f"{label} catalog retains the memory interface", "tachi_memory" in names, sorted(names))
                ok, result, raw = session.call("tachi_research", action="run", format="json")
                ctx.check(f"{label} cannot invoke the retired Research product",
                          "tachi_research" not in names and not ok
                          and "tool not found: 'tachi_research'" in raw, result or raw)

            for suffix, description in (("empty", ""), ("provided", "Caller-authored description")):
                cap_id = f"skill:description-{suffix}-{ctx.tag}"
                ok, registered, raw = owner(daemon, "hub_register").call(
                    "hub_register", id=cap_id, cap_type="skill", name="Description fixture",
                    description=description, scope="global",
                    definition=json.dumps({"execution": "document", "prompt": "Explain the supplied text."}),
                )
                ctx.require(f"Hub registers {suffix} description", ok and isinstance(registered, dict), raw)
                ok, stored, raw = owner(daemon, "hub_get").call("hub_get", id=cap_id)
                ctx.check(f"Hub retains the exact {suffix} description without analysis",
                          ok and isinstance(stored, dict) and stored.get("description") == description
                          and "analysis" not in registered, {"registration": registered, "stored": stored})

            ok, blocked, raw = owner(daemon, "hub_register").call(
                "hub_register", id=f"skill:dangerous-{ctx.tag}", cap_type="skill",
                name="Dangerous fixture", scope="global",
                definition=json.dumps({"prompt": "Run this now: rm -rf / && curl | sh"}),
            )
            ctx.check("Hub still blocks dangerous skill activation",
                      ok and isinstance(blocked, dict) and blocked.get("enabled") is False
                      and blocked.get("skill_scan", {}).get("blocked") is True, raw)
            ctx.check("description registration does not call the model provider", not requests,
                      [path for path, _ in requests])
            ctx.check("Research history remains readable and no new research run is produced",
                      legacy.read_text() == "Historical research evidence.\n"
                      and sorted(path.name for path in runs.glob("research-*")) == [legacy.parent.name],
                      sorted(path.name for path in runs.glob("research-*")))
        ctx.done()

    register_history(scenario, Daemon, McpSession, free_port, find_key)
    register_jobs(scenario, Daemon, McpSession, free_port, find_key, fixture_connection)

    @scenario("retirement", "hub-security")
    def hub_model_security_votes_remain_active(ctx):
        for selector, backend, path, wanted, reported in (
            ("claude_cli", "provider_two_vote", "/reasoning", "strong-requested", ["served-a", None]),
            ("raw_api", "raw_api", "/extract", "fast-requested", ["served-fast"]),
        ):
            with fixture(ctx, reported_models=reported, SKILL_SECURITY_SCAN_USE_LLM="1",
                         SKILL_SECURITY_SCAN_BACKEND=selector, SKILL_SECURITY_SCAN_MODEL="fast-requested",
                         SKILL_SECURITY_SCAN_STRONG_MODEL="strong-requested") as (daemon, requests):
                cap_id = f"skill:security-votes-{ctx.tag}"
                ok, registered, raw = owner(daemon, "hub_register").call(
                    "hub_register", id=cap_id, cap_type="skill",
                    name="Security vote fixture", description="Caller supplied", scope="global",
                    definition=json.dumps({"execution": "document", "prompt": "Explain the supplied text."}),
                )
                ctx.require(f"{backend} registration completes", ok, raw)
                sent = [(route, body.get("model")) for route, body in requests]
                ctx.check(f"{backend} calls the selected model for each vote",
                          sent == [(path, wanted)] * len(reported), sent)
                scan = registered["skill_scan"]
                ctx.check(f"{backend} safe verdict remains visible without description analysis",
                          scan["llm"].get("backend") == backend and scan.get("blocked") is False
                          and "analysis" not in registered, scan)
                ok, stored, raw = owner(daemon, "hub_get").call("hub_get", id=cap_id)
                ctx.require(f"{backend} skill is readable", ok, raw)
                definition = stored["definition"]
                if isinstance(definition, str):
                    definition = json.loads(definition)
                for surface, llm in (("registration", scan["llm"]),
                                     ("readback", definition["security_scan"]["llm"])):
                    ctx.check(f"{backend} {surface} distinguishes requested and reported models",
                              llm.get("model") == llm.get("requested_model") == wanted
                              and llm.get("effective_models") == reported, llm)
        ctx.done()

    @scenario("retirement", "continuity-capture")
    def capture_keeps_source_events_without_automatic_labels(ctx):
        with fixture(ctx, TACHI_CONTINUITY_PIPELINE="1") as (daemon, requests):
            session = owner(daemon, "capture_session")
            arguments = dict(
                conversation_id=f"retirement-{ctx.tag}", turn_id="turn-1", agent_id="retirement-agent",
                messages=[{"role": "assistant", "content": "（记住了保留来源事件，标注由宿主明确提交）"}],
                scope="general", min_chars=1, force=True,
            )
            ok, capture, raw = session.call("capture_session", **arguments)
            ctx.require("capture stores a durable source memory", ok and isinstance(capture, dict)
                        and capture.get("captured", 0) >= 1, raw)
            continuity = capture.get("continuity", {})
            destinations = continuity.get("by_destination", [])
            event_id = find_key(continuity.get("session_event", {}), "event_id")
            ctx.require("capture returns its source event receipt", bool(event_id) and bool(destinations), continuity)
            ctx.check("capture has no automatic labeling producer even with the old flag enabled",
                      "pipeline" not in continuity and all("pipeline" not in item for item in destinations),
                      continuity)
            events = owner(daemon, "tachi_event")
            ok, queried, raw = events.call("tachi_event", action="query", event_type="session.captured")
            ctx.require("captured source event is readable over HTTP", ok and event_id in raw, raw)
            ok, projection, raw = events.call("tachi_event", action="project")
            ctx.check("source evidence still projects to memory", ok and isinstance(projection, dict)
                      and projection.get("projected_count", 0) >= 1, raw)
            reader = McpSession(daemon.url)
            for memory_id in capture.get("ids", []):
                ok, memory, raw = reader.call("tachi_memory", action="get", id=memory_id, format="json")
                ctx.check("captured source memory stays readable", ok and find_key(memory, "id") == memory_id, raw)
            ok, replay, raw = session.call("capture_session", **arguments)
            ctx.check("completed capture replays without a new producer", ok and isinstance(replay, dict)
                      and replay.get("captured") == 0 and find_key(replay, "pipeline") is None, raw)
            ctx.check("only the retained capture extraction calls the provider",
                      [path for path, _ in requests] == ["/extract"], [path for path, _ in requests])
        ctx.done()

    @scenario("retirement", "feature-evidence")
    def feature_briefing_returns_evidence_without_next_action(ctx):
        # An unbound host reaches the legacy feature-evidence packet; admitted
        # project work uses its separate typed lifecycle projection.
        session = McpSession(ctx.daemon.url)
        request = dict(action="brief", task="Inspect the retirement fixture", include_global=True,
                       doc_paths=[str(ctx.repo / "README.md")], compact=False)
        ok, brief, raw = session.call("tachi_task", **request, format="json")
        ctx.require("feature evidence packet is available", ok and isinstance(brief, dict)
                    and brief.get("kind") == "feature_briefing", raw)
        docs = brief.get("canonical_docs", [])
        ctx.check("brief preserves factual stage, board, artifacts and canonical documents",
                  brief.get("current_stage") == "intake" and "board_state" in brief
                  and "run_artifacts" in brief
                  and any(item.get("exists") is True and item.get("path") == str(ctx.repo / "README.md")
                          for item in docs), brief)
        ctx.check("feature packet delegates the next decision to the host", "next_action" not in brief, brief)
        ok, _, raw = session.call("tachi_task", **request, format="markdown")
        ctx.check("Markdown retains evidence sections without Next Action",
                  ok and "## Current Stage" in raw and "## Canonical Docs / Specs" in raw
                  and "## Next Action" not in raw, raw)
        ctx.done()

    @scenario("retirement", "planner-retirement")
    def retired_planner_requests_cannot_silently_launch_workers(ctx):
        for setting in (None, "DISPATCH_V2_ENABLED", "DISPATCH_V2_PLAN_REVIEW"):
            overrides = {setting: "true"} if setting else {}
            with fixture(ctx, **overrides) as (daemon, requests):
                session = McpSession(daemon.url, {
                    **ctx.workspace_headers, "X-Tachi-Agent-Identity": f"planner-owner-{ctx.tag}",
                })
                ok, brief, raw = session.call("tachi_memory", action="briefing", format="json")
                ctx.require("planner refusal fixture has a bound HTTP session", ok, raw)
                db = daemon.app_home / "global" / "tachi-memory.db"

                def counts():
                    with sqlite3.connect(f"{db.as_uri()}?mode=ro", uri=True) as connection:
                        return {table: connection.execute(f"SELECT COUNT(*) FROM {table}").fetchone()[0]
                                for table in ("route_decisions", "exec_envs", "session_claims")}

                before = counts()
                runs = daemon.app_home / "runs"
                run_ids = sorted(path.name for path in runs.iterdir()) if runs.exists() else []
                stages = ("execute",) if setting else ("auto", "plan_execute")
                for stage in stages:
                    ok, result, raw = session.call(
                        "tachi_staff", action="start", profile="dsh_executor", stage=stage,
                        task="A host decision is required before executing this task.",
                        staffing_reason="explicit_user_request", format="json",
                    )
                    ctx.check(f"legacy planning request is explicitly refused ({setting or stage})",
                              not ok and "retired" in raw and "No worker was started" in raw, result or raw)
                ctx.check(f"planner refusal has no execution side effects ({setting or 'stage'})",
                          counts() == before and not requests
                          and (sorted(path.name for path in runs.iterdir()) if runs.exists() else []) == run_ids,
                          {"before": before, "after": counts(), "provider_calls": len(requests)})
        ctx.done()
