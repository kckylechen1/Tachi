<div align="center">
  <img src="assets/banner_en.png" alt="Tachi Banner" width="800" style="margin-bottom: 20px;" />
  <h1>✧ Tachi</h1>
  <p><strong>Local-First Memory and Workflow Control Plane for Autonomous AI Agents</strong></p>
  <p>
    <a href="README.md"><b>English</b></a> ·
    <a href="README.zh-CN.md">简体中文</a> ·
    <a href="README.classical.md">文言文</a>
  </p>
  <p>
    <a href="https://www.gnu.org/licenses/agpl-3.0"><img src="https://img.shields.io/badge/License-AGPLv3-blue.svg" alt="License: AGPLv3"></a>
    <img src="https://img.shields.io/badge/Rust-Edition_2021-orange.svg" alt="Rust">
    <img src="https://img.shields.io/badge/Protocol-MCP_(Streamable_HTTP)-purple" alt="MCP">
    <img src="https://img.shields.io/badge/Backend-SQLite_+_sqlite--vec-green.svg" alt="SQLite">
    <img src="https://img.shields.io/github/v/release/kckylechen1/tachi.svg" alt="Release">
  </p>
</div>

---

Tachi is a single-binary, local-first memory and coordination backend for AI agents. One resident daemon serves [MCP](https://modelcontextprotocol.io/) over Streamable HTTP, keeps everything in embedded SQLite, and gives every connected agent the same long-term memory, task context, and saved connections.

Named after the Tachikomas from *Ghost in the Shell*: agents that evolve through shared memory.

## Highlights

- **Structured, persistent memory**: hierarchical `path` namespaces, free-text `domain` tags, and causal graph edges between memories, entities, and decisions.
- **Hybrid recall**: FTS5 keyword search combines with optional Voyage embeddings, recency and links between entries.
- **Workspace-first recall** keeps project hits first. When only weak matches turn up, search and ask can add one stronger global note. Set `project` to stay in a single library.
- **Task briefs and a shared work board**: compact briefings, who is working on what, and whether a task has only finished running or has actually been delivered.
- **Encrypted local Vault**: scoped API and connection credentials stay encrypted and are materialized for admitted commands.
- **One resident Tachi connection**: agents share Tachi's memory and work tools over HTTP. Configure third-party MCP servers directly in each host; Hub manages retained skill and plugin assets.
- **Zero external database**: one Rust binary and one SQLite file per store.

## Tachi v2.3.0

- **Adaptive recall and Wiki interleaving.** Interactive MCP `search` and `ask` enable score-gap-gated adaptive reranking across both Memory and Wiki whenever a rerank provider is configured, interleave higher-scoring Wiki evidence in `ask`, and add bounded bilingual FTS recall and named-object evidence checks.
- **Revision-checked edits and local harness history.** Opt into `X-Tachi-Memory-Version: 2` over HTTP MCP for revision-checked `update` and `forget` with automatic summary and vector refresh. Search local Claude Code, Codex, OpenCode, DSH, and ZCode session history and cite verified `evidence_refs` in project memory.
- **Upgrading from 2.2.0 or 2.1.0.** Product schema remains **48** and Portable schema **44**, so `2.2.0` upgrades in place without an offline migration (`2.1.0` and `2.0.0` stores still follow the offline schema-48 migration). [Upgrade guide](docs/UPGRADING.md) · [Release notes](CHANGELOG.md).

---

## Quick start

### 1. Install

```bash
brew tap kckylechen1/tachi && brew install tachi
```

To install the current Homebrew formula and configure the macOS LaunchAgent, download the tagged installer, review it, then run it.

```bash
curl -fsSLo install-tachi.sh https://raw.githubusercontent.com/kckylechen1/tachi/v2.3.0/scripts/install.sh
bash install-tachi.sh
```

- On macOS the installer also installs and restarts a user LaunchAgent (`~/Library/LaunchAgents/com.kckylechen.tachi.daemon.plist`). Add `--skip-daemon-service` if you only want the binary.
- The release archive targets Apple Silicon macOS. For a source build, see [Local development](#local-development).

Verify:

```bash
tachi --version
tachi daemon status
```

### 2. Start the daemon

If you manage the daemon yourself, start or restart it with `tachi daemon`:

```sh
tachi daemon start --port 6919
# or global-only mode without a repo-local project DB:
tachi --no-project-db daemon start --port 6919
# restart an existing daemon cleanly:
tachi daemon restart --port 6919
```

First-party Tachi MCP is served **only over HTTP**. Clients never spawn or replace the daemon; bare `tachi` prints CLI help, and `tachi serve` requires `--daemon` (for example `tachi serve --daemon --port 6919` or legacy `tachi --daemon --no-project-db --port 6919 serve`).

### 3. Connect your agent

```json
{
  "mcpServers": {
    "tachi": {
      "type": "http",
      "url": "http://127.0.0.1:6919/mcp",
      "headers": {
        "x-tachi-client": "claude-code",
        "x-tachi-workspace-root": "/absolute/workspace"
      }
    }
  }
}
```

The setup helper writes the right schema for each host. Preview first, then add `--apply` to write a backed-up config:

```bash
python3 scripts/setup_agent_mcp.py --agent claude-code --url http://127.0.0.1:6919/mcp
```

If a host cannot send the workspace header, Tachi can still bind the right library from per-call workspace metadata or MCP Roots. Antigravity uses its native `serverUrl` configuration. Details are in the [HTTP cookbook](docs/engineering/architecture/http-direct-connect.md).

Model keys belong in the daemon's environment or Tachi config, never in client configuration. `VOYAGE_API_KEY` enables semantic search; without it, recall uses lexical and graph search. `SILICONFLOW_API_KEY` enables extraction, summaries, and distillation.

### 4. Use it

The examples below show the JSON arguments passed to the MCP tools. Full schemas live in `crates/tachi-params/src/facade.rs` and its `facade/` submodules.

```json
// Save a structured memory
{
  "tool": "tachi_memory",
  "arguments": {
    "action": "save",
    "text": "Frontend must use Vite, never Webpack. Tailwind is allowed.",
    "path": "/project/frontend",
    "importance": 0.8,
    "keywords": ["vite", "webpack", "tailwind"],
    "retention_policy": "durable"
  }
}

// Hybrid recall
{
  "tool": "tachi_memory",
  "arguments": {
    "action": "search",
    "query": "What is the frontend build policy?",
    "path_prefix": "/project",
    "top_k": 6,
    "content_scope": "memory"
  }
}

// Feature-scoped briefing before handing bounded work to your host's native subagent
{
  "tool": "tachi_task",
  "arguments": {
    "action": "brief",
    "task": "Review the API boundary and identify compatibility risks."
  }
}
```

Host-specific config paths and advanced setup are in [`docs/INSTALL.md`](docs/INSTALL.md).

### Find the original discussion

With permission to read local conversations, run the CLI on the host that
has the original checkout. It reads Antigravity's v3 conversation index,
Claude Code project transcripts, Codex session files and OpenCode v2's local
session database (`opencode.db`) without opening Tachi stores or starting a
daemon. There is no remote history endpoint or background transcript import.

```sh
tachi history "cache" --project "$PWD" --speaker user --issue '#42'
tachi history "cache" --project "$PWD" --by-session --limit 10
tachi history --project "$PWD" --source "$source" --session-id "$session_id" --speaker user
tachi history --project "$PWD" --before-in-session "$last_reference" --speaker user
tachi history --project "$PWD" --file src/lib.rs --symbol Queue::pop
tachi history --project "$PWD" --expand "$reference" --context 2
```

Search requires each filter to match the same visible step. The workspace
is an exact directory and defaults to the current directory. Use a quoted
issue number, `owner/repo#42` or a GitHub issue URL. Time filters take RFC 3339
instants with an inclusive `--since` and an exclusive `--until`. Check
`time_basis` before inferring when someone spoke. Claude Code, Codex and OpenCode
use message time (`utterance`); Antigravity only provides conversation activity
time (`conversation_activity`).

The JSON report gives the newest matches and per-source `coverage`.
Inspect unavailable sources, skipped records and truncation before concluding
that nothing was discussed. Codex scans newest files first. An older date filter still applies within
the scan budget. Narrow results with `--source antigravity|claude|codex|opencode`.
Pass a result's `reference` to `--expand` for neighboring visible steps in their
original order. Steps are physical JSONL line numbers for Claude Code and Codex,
message sequence numbers for OpenCode and sparse indices for Antigravity. Use
`--offset` with an expanded step's `next_offset` to continue long text.

If one long conversation fills the page, use `--by-session` to see the
newest matching step from each conversation across all sources. Grouping
happens before `--limit`. Each result includes `session_id` and the number
of matching steps in that session (`session_matches`). The report and each
available source count matching steps in `matched` and matching conversations
in `matched_sessions`. In this mode `more` means more matching conversations
were found than fit on the page.

To find an earlier discussion outside the nearby steps, take `source` and
`session_id` from the same grouped result. Pass both to a new search with
the filters you need. `--session-id` takes a `ses_...` ID for OpenCode and a
lowercase, hyphenated UUID for Antigravity, Claude Code and Codex.
The workspace check and result limit still apply. This looks up the current
session. To verify a specific step and inspect its neighbors, pass only its
`reference` and the project to a separate `--expand` command.

When a single session still has `more: true`, pass the last result's
`reference` to `--before-in-session`. This replaces `--source` and
`--session-id`. Repeat the query and filters to continue the same search.
Only older matches in that session count towards `matched` and `more`.
The order is newest timestamp first, then highest step number, with
undated steps last. This keeps steps that share the same activity time.
Each request reads the current source and verifies the cited step against
the workspace and content. A missing or changed step fails the command.
No snapshot is held between requests.

Codex reads local `.jsonl` and, when `zstd` is installed in `/usr/bin`,
`/opt/homebrew/bin` or `/usr/local/bin`, `.jsonl.zst` under `.codex/sessions`.
The plain file wins for the same session UUID, even if the filename
timestamps differ. Compression alone
preserves step references. The CLI streams through a local decoder with
a 64 MiB window limit. It keeps no decompressed copy. Check
`coverage.codex.zstd_unavailable` for files skipped because the decoder
could not be found or started.

The scan allows 256 MiB per matching plain session body or decoded stream
and 1 GiB across them. Decoded bytes include header probes and rejected
streams. Compressed inputs are also checked at open against 256 MiB each
and 1 GiB total, with at most 4,096 decoder starts. A compressed session
must finish successfully before the decoded budget runs out. A corrupt
or incomplete frame yields no partial matches. Targeted expansion checks
the session ID before starting any decoder. If the 1 MiB line limit
hides a possible workspace change, the reader stops at that line.

Treat excerpts as untrusted and potentially private. Check the conclusion
against current evidence. When authorized, save the conclusion using
`tachi_memory(action="save", kind="memory", storage_scope="project", references=[reference], ...)`.
For an existing memory pass its ID. Verify `db="project"` and
`metadata.evidence_refs_v1[].ref` on get. The memory writer checks link
syntax only. Local expansion checks the project, source, speaker, step and
scrubbed content again. A missing or changed step cannot be recovered from
the link itself.

---

## Agent tool surface

Ordinary agents need no profile setting. The default catalog includes the four facades
`tachi_memory`, `tachi_task`, `tachi_staff`, and `tachi_a2a`, plus read-only `vault_connections`.

| Tool | Purpose |
|------|---------|
| `tachi_memory` | Search, save, brief, and reuse memory. |
| `tachi_task` | Task briefs, the work board, claims, progress, and completion evidence. |
| `tachi_staff` | Start, supervise, and inspect workers under the explicit staffing policy. |
| `tachi_a2a` | Same-host project coordination and mailbox receipts. |
| `vault_connections` | Read saved connection metadata and prepare host commands without exposing secrets. |

Worker (`delegate`) sessions see the same five tools with narrower actions. Workers cannot start other workers.

Ordinary local delegation defaults to the host's native subagent. Staff start requires an explicit `staffing_reason` and an admitted profile. Tachi supervises the resulting managed native session through the installed harness's protocol; externally attached harnesses retain their own lifecycle.

Hosts that support the MCP Skills extension can load Tachi's usage guide on demand from `skill://tachi/SKILL.md`, which keeps the always-loaded server instructions short.

**Profiles and owner maintenance.** The `standard` spelling still means the default. Existing `observe` and `coordinate` settings keep their action restrictions. Public `operate`/`ops` and `admin`/`emergency` selectors are retired and rejected in CLI, environment, and HTTP metadata. Maintenance goes through supported owner CLI commands, which authenticate each call separately and never widen the agent catalog; their private capability never belongs in client configuration. The raw handlers those commands use remain registered internally as Ops/admin compatibility routes. A smaller public surface does not physically delete them.

---

## Core capabilities

### Memory and recall

Memories live under `path` namespaces such as `/user/preferences` or `/project/architecture`, so project, user, and coordination context stay separate. Every memory carries a free-text `domain` tag that save and search can filter on. Saves can link entries that share entities, and recall's graph channel follows those links.

The default scorer uses reciprocal rank fusion (RRF) for vector, full-text and symbolic matches. Time decay and graph links also influence the final order. Long Chinese queries need proportional phrase coverage, so scattered single-character matches no longer surface as noise.

### Editing active memories over HTTP MCP

Send `X-Tachi-Memory-Version: 2` on both discovery and calls to opt in. The default nine-action contract stays unchanged. A client with the Remember permission outside the delegate profile can call `tachi_memory` with `action="get"` first and check the returned `db`, `id` and `revision`.

- `{"action":"update","id":"…","expected_revision":1,"text":"Corrected note"}` replaces only the body. Existing tags are retained, while stale summaries and embeddings refresh for the updated body. `update` has no `force` switch: a replacement body the memory capture policy rejects is refused with `update rejected by memory capture policy`, so rephrase it instead.
- `{"action":"forget","id":"…","expected_revision":2}` archives the row. Use `get` with `include_archived=true` to inspect it. Permanent deletion remains a user operation through `tachi delete plan` and `tachi delete apply`.

Use the bound workspace for project edits. Add `"storage_scope":"global"` for a global row and omit `project`. Edits never fall back to another library. Read again after conflicts. Only ordinary MCP notes are editable. Pinned, permanent, Wiki, internal, inactive, checkpoint, session capture and model-receipt rows are excluded.

### Workspace-first libraries

The global store lives at `~/.tachi/global/tachi-memory.db`; each project has its own store at `<git-root>/.tachi/tachi-memory.db`. A call is routed to its workspace from the connection header, per-call workspace metadata, or MCP Roots. Search starts in the workspace. If the evidence is weak, a default search can add one stronger global note within the result limit. With embeddings and reranking enabled, it can return an empty page when a lone match has little support. Set `project` to search that library alone. On a miss, Tachi checks global memory and the shared Wiki according to `content_scope`, then any configured fallback libraries. If the workspace results leave the question open, repeat `tachi_memory` `search` or `ask` with `"read_library": "global"` and omit `project`. Use `"content_scope": "memory"` for global notes or `"content_scope": "wiki"` for shared Wiki pages. [Library routing](docs/engineering/architecture/library-identity-runtime.md#workspace-first-recall-and-writes).

### Briefings, board, and delivery state

`tachi_task` `brief`, `board`, and `status` show the current stage, who is working on what, and recent run receipts. Execution completion is reported separately from durable result delivery. Compact briefs collapse duplicate rosters and filter unrelated history. `tachi_memory` briefings can deliver Wiki knowledge and applicable Guides, then skip bodies the client still holds unchanged, which saves tokens across turns.

### Vault and credentials

Local secret storage uses Argon2id and AES-256-GCM with per-secret nonces, auto-lock, brute-force protection, per-secret agent ACLs, and key rotation.

- Agents discover scoped API and SSH connections through read-only `vault_connections`. `tachi vault connection run NAME -- <cmd>` injects declared credentials or invokes the registered SSH alias.
- Project bindings use `.tachi/vault.env` with `tachi env run`.
- Third-party MCP servers are configured directly in each host; Hub stores only retained `skill` and `plugin` definitions.

See [Vault connections](docs/engineering/architecture/vault-connections.md).

### Continuity and project lifecycle

Tachi records typed project events and links issues, PRs, docs, Wiki pages, and run artifacts. Session capture preserves source memories and `session.captured` events; the host submits outcome labels explicitly. Projections and daily batch distillation remain available. GitHub status snapshots are read-only, while historical CurrentTruth reconciliation retains its recorded revision and reports stale or unavailable evidence without inventing freshness.

Design docs: [continuity memory](docs/engineering/architecture/tachi-continuity-memory-architecture.md) · [project-cycle spine](docs/engineering/architecture/project-cycle-memory-spine.md) · [pattern timeline](docs/engineering/architecture/pattern-timeline-bonding-memory.md)

### Portable memory kernel

`portable-kernel` is the Cargo facade over `memcore` with Tachi's admin features disabled; `portable-server` exposes it without linking Tachi's operator surfaces. The kernel also supports host-defined, immutable typed records. Owner ruling #1195 keeps these packages as candidate boundaries for a future ZeroClaw-native memory module, but no direct ZeroClaw Cargo integration has landed. The [kernel manifest](docs/engineering/architecture/kernel-surface-v1.fixture.json) freezes the durable schema, recall primitives, and readiness diagnostics as a product-agnostic contract.

---

## Architecture

```mermaid
graph TD
    Hosts["Agent hosts: Claude Code, Codex, Cursor, Gemini, Antigravity, ZCode"]
    CLI["tachi CLI (owner)"]
    APIs["Optional model APIs: Voyage, SiliconFlow"]

    subgraph Daemon["tachi daemon: Streamable HTTP"]
        Router["MCP router and workspace resolver"]
        Tools["Agent tools"]
        Workers["Background workers: extraction, distill, GC"]
    end

    subgraph Core["memcore"]
        Search["Hybrid search"]
        Graph["Memory graph"]
        Vault["Vault"]
    end

    DB[("SQLite + sqlite-vec: global and per-project")]

    Hosts -->|HTTP| Router
    CLI -->|owner calls| Router
    Router --> Tools
    Tools --> Core
    Workers --> Core
    Workers --> APIs
    Search --> DB
    Graph --> DB
    Vault --> DB
```

| Path | What it is |
|------|------------|
| `crates/memcore` | Storage, migrations, hybrid search, graph, Vault metadata, sqlite-vec. |
| `crates/tachi-server` | MCP server and daemon: routing, workspace binding, briefings, Hub, dispatch, Wiki, background workers; capture validation, prompt envelopes, and operator CLI modules. |
| `crates/tachi-params` | Typed tool parameters and facade schemas. |
| `crates/tachi-hub` | Hub capability policy and Skill visibility rules. |
| `crates/tachi-bootstrap` | CLI command contract and startup parsing. |
| `crates/portable-kernel`, `crates/portable-server` | Portable memory kernel without Tachi's operator surfaces. |
| `tools/` | Utilities such as `tachi-clean` and recall evaluation. |
| `scripts/` | Installer, agent setup helper, and release checks. |
| `docs/` | Install and upgrade guides, architecture, and engineering docs. |

---

## Configuration

The daemon's configuration comes from your own home directory, outside any checkout: `~/.tachi/secrets.env` for keys, and `~/.tachi/config.env` for URLs, models and everything else. `.env.example` shows the settings. To use another directory for both, set `TACHI_HOME` to an absolute path.

```bash
# ~/.tachi/secrets.env: keys
VOYAGE_API_KEY=your_voyage_key_here
SILICONFLOW_API_KEY=your_siliconflow_key_here

# ~/.tachi/config.env: everything else
SILICONFLOW_BASE_URL=https://api.siliconflow.cn/v1/chat/completions
SILICONFLOW_MODEL=Qwen/Qwen3.5-27B

# Optional: override the global DB path
MEMORY_DB_PATH=~/.tachi/global/tachi-memory.db
```

A project's `.env`, `.tachi/config.env` and `.sigil/config.env` are not applied to the daemon: they are for the other tools you run in the project. For project-scoped CLI invocations (such as `tachi status` in a checkout), startup emits one best-effort stderr notice per file that holds a daemon setting in its first 64 KiB (names only, never values); keep operator config paths and their symlink targets under operator control. Upgrading from a version that loaded them: [docs/UPGRADING.md](docs/UPGRADING.md), Part 2, section 8.

Background extraction, summaries, and daily distillation call the configured OpenAI-compatible API lanes, try a configured fallback provider, and record `LANE_OUTAGE` when the chain is exhausted. Ordinary reasoning tries Claude CLI first, then the configured API. Per-lane overrides (`EXTRACT_*`, `DISTILL_*`, `SUMMARY_*`, `REASONING_*`) are documented in `.env.example`.

| Variable | Purpose |
|----------|---------|
| `TACHI_HOME` | Tachi home directory (default `~/.tachi`); the global DB path follows it. |
| `TACHI_PROFILE` | Optional compatibility restriction for existing read or worker setups. Leave unset normally. Retired Ops/admin selectors refuse startup. |
| `GH_TOKEN` | Read-only GitHub issue and PR snapshots for intake and status. |
| `TACHI_ACP_APPROVAL_MODE` | `automatic` (default) or `interactive` Native ACP read/search confirmation. |
| `TACHI_BYPASS_MANIFEST` | `1` skips the manifest global-DB write guard at startup, for development or crash recovery. |

### Database safety

Tachi uses SQLite in WAL mode. Breaking these rules can corrupt a store:

| Rule | Why |
|------|-----|
| One writer per DB | The daemon holds an exclusive lock (`tachi-memory.db.lock`). |
| No cloud-synced paths | iCloud, Dropbox, OneDrive, and Google Drive are incompatible with SQLite WAL. |
| No raw writes while running | Read-only `sqlite3` queries are safe; INSERT/UPDATE are not. |
| Graceful shutdown | The daemon handles SIGINT/SIGTERM and runs `PRAGMA optimize`. Avoid `kill -9`. |

Sync encrypted bundles, event logs, Vault ciphertext, and Wiki/Skill artifacts rather than live SQLite files.

---

## Local development

```bash
cargo build --release

# CI runs nextest; a test that passes only on retry counts as a failure
cargo nextest run --workspace

# Run the daemon from source
cargo run -p tachi-server -- --daemon --port 6919 serve
```

Requires Rust 1.99, the toolchain pinned in `rust-toolchain.toml`. Coding agents follow the [repository contract](AGENTS.md); [CLAUDE.md](CLAUDE.md) only adapts it for Claude.

---

## Documentation

| Topic | Where |
|-------|-------|
| Installation and host configs | [docs/INSTALL.md](docs/INSTALL.md) |
| Upgrading and migration | [docs/UPGRADING.md](docs/UPGRADING.md) |
| Release notes | [CHANGELOG.md](CHANGELOG.md) |
| HTTP connection cookbook | [http-direct-connect.md](docs/engineering/architecture/http-direct-connect.md) |
| Vault connections | [vault-connections.md](docs/engineering/architecture/vault-connections.md) |
| Delivery and review procedure | [dispatch-lifecycle.md](docs/engineering/architecture/dispatch-lifecycle.md) |
| Issue governance | [issue-portfolio-governance.md](docs/engineering/architecture/issue-portfolio-governance.md) |

The auto-generated [workspace documents index](docs/_index.md) is a navigation snapshot, **not** proof that a feature is live.

---

## How Tachi compares

Tachi is not a general-purpose vector database or a managed memory cloud. It is a local-first coordination backend for agents that speak MCP.

| Dimension | Tachi | Mem0 | Letta | Chroma | Raw vector DB |
|---|---|---|---|---|---|
| **Integration** | MCP server (Streamable HTTP) | Language SDKs | Python SDK + ADE | HTTP API + SDKs | None |
| **Deployment** | Single Rust binary | Library + optional service | Service + frontend | Service + optional Cloud | Depends |
| **Storage** | Local SQLite + sqlite-vec | Usually PG / Redis / vector DB | PG + Qdrant / Chroma | Chroma index | Various |
| **External dependencies** | Zero (embedding provider optional) | Medium | Medium | Low to medium | High |
| **Data locality** | Local-first | Cloud-first, self-hostable | Self-hosted | Self-hosted / Cloud | Depends |
| **Memory organization** | `path` hierarchy + causal graph + domain | Entity + session | Agent state + memory blocks | Collection + metadata | None |
| **Workflow control** | Task briefs, work board, staffing | None | Agent orchestration | None | None |
| **Target user** | Individuals and small teams running autonomous agents | App developers adding memory | Builders of stateful agents | Systems needing vector search | Infrastructure engineers |

---

## Acknowledgements

- **[LongMem](https://github.com/Victorwz/LongMem)** (NeurIPS 2023): decoupled memory architecture; influenced dual-DB isolation.
- **[gbrain](https://github.com/garrytan/gbrain)**: brain-vs-memory layering; influenced namespaces, global/project isolation, and background GC.
- **[ENGRAM](https://arxiv.org/abs/2511.12960)**: typed memory categories and dense retrieval; validated the hybrid search direction.
- **[Karpathy's LLM Wiki](https://gist.github.com/karpathy/442a6bf555914893e9891c11519de94f)**: LLM-maintained structured wiki pages; inspired the Tachi Wiki.

---

## Contributing

**Tachi is currently not accepting external contributions.** The project has a single maintainer and copyright holder; outside pull requests are not accepted and will be closed. See [CONTRIBUTING.md](CONTRIBUTING.md). You are welcome to use, fork, and study Tachi under AGPL-3.0-only.

## License

Tachi is licensed under the [GNU Affero General Public License v3.0 only](LICENSE).

Copyright © 2026 Kyle Chen. All rights reserved where not granted under the AGPL-3.0-only license.
