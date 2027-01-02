# Upgrading Tachi

This guide explains what changes between versions and what you need to do. Use [INSTALL Step 1b](INSTALL.md#step-1b-upgrade-an-existing-installation-to-220) for the ordered commands to stop services, back up stores and the binary, migrate and restart.

| You are coming from | Read |
|---|---|
| 2.3.0 or 2.2.0 | [Part 5. Upgrade to 2.3.1](#part-5-220-or-230-to-231) (Product schema 48 → 49) |
| 2.1.0 | [Part 3. Upgrade to 2.2.0](#part-3-210-to-220), then [Part 5](#part-5-220-or-230-to-231) |
| 2.0.0 | [Part 2. Upgrade to 2.1.0](#part-2-200-to-210), then Parts 3 and 5 |
| 1.9.x or earlier | [Part 1. Upgrade to 2.0.0](#part-1-19x-to-200), then Parts 2, 3, and 5 |
| Any version, with scripts or prompts that name older tools | [Retired and removed surfaces](#retired-and-removed-surfaces) |

---

## Part 1: 1.9.x to 2.0.0

2.0.0 is a major release. The on-disk schema moves from 28 to 39, standalone store files are renamed, and several model-facing routes were removed.

### What changes

- **Schema 28 to 39.** A binary refuses to open a store stamped newer than it supports. Once a store reaches 39, roll back by restoring the backup, not by reinstalling the old binary.
- **Store filename.** Standalone stores are now `tachi-memory.db`. Ordinary opens refuse an existing `memory.db`; it must be converted offline first. Conversion leaves a compatibility symlink for this release window.
- **Task status.** `tachi_task(action='status')` now carries CurrentTruth work facts (board column, blockers, top action) for the resolved refs. It orients you; it is not a completion verdict.
- **Dispatch V2 plans** now live at `<run_dir>/status.json#/model_plan`. V1 single-stage dispatch is unchanged.

### What to do

For an upgrade from a Product store at schema 1–38 to today's v2.2.0, use the archived v2.1.0 binary as an intermediate step. The v2.2.0 migrator requires schema 39 or later.

1. Record the running service's actual binary, absolute Tachi home, global/project DB paths and resolved symlink targets. Stop every reader, writer and supervisor. Back up the old executable, the complete effective home and every physical store directory, including external DBs and SQLite sidecars.
2. Download and verify the Apple Silicon CLI from the [v2.1.0 release](https://github.com/kckylechen1/Tachi/releases/tag/v2.1.0). Use its full path; Homebrew supplies the current version. With the verified service home and DB scope selected, use this archived CLI to plan and convert any legacy standalone filenames offline, then plan and apply the schema migration.
3. While still stopped, use the same v2.1.0 executable and scope to confirm each bridged Product store is at 41. Only then switch to v2.2.0 and follow Part 3. [INSTALL Step 1b](INSTALL.md#step-1b-upgrade-an-existing-installation-to-220) gives the commands and the findings to check at each stage.

---

<a id="part-2-changes-on-main-since-200"></a>

## Part 2: 2.0.0 to 2.1.0

v2.1.0 advanced the store schema from 39 to 41 and introduced the resident HTTP client configuration. The schema numbers in this section apply when installing v2.1.0.

### 0. Schema 39 to 41

| Version | Sentinel | Scope | What it adds |
|---|---|---|---|
| 40 | `v40_work_claim_project_binding` | Product | Project binding columns for work claims |
| 41 | `v41_host_typed_records` | Portable | Host-defined immutable typed records |

For a historical upgrade specifically to **v2.1.0**:

1. Stop all readers, writers and supervisors. Back up the verified home, actual store directories and v2.0.0 service executable as described in [INSTALL Step 1b](INSTALL.md#step-1b-upgrade-an-existing-installation-to-220).
2. Use the verified v2.1.0 archive and the full-path `bridge_cli` and `scoped` invocation in Step 1b. Run `scoped "$bridge_cli" migrate --json`; inspect its paths against the inventory, then run `scoped "$bridge_cli" migrate --apply --json`. With the daemon stopped, a new scoped plan must show every existing store `up_to_date` at 41.
3. A v2.0.0 binary refuses a store stamped 41. To roll back, restore the old executable, complete stores and original bindings before restarting v2.0.0.

Because v41 is a Portable migration, Portable-profile stores (for example, downstream consumers of `portable-kernel`) also advance to 41 when opened by a kernel that includes it. Pin downstream kernels deliberately and keep a backup of any store you replay against a newer kernel.

### 1. Tachi MCP is HTTP-only

First-party Tachi MCP is served only by the resident HTTP daemon. Clients no longer launch Tachi as a subprocess, and bare `tachi` or `tachi serve` refuse to start an MCP pipe.

To update an existing setup:

1. Start the daemon once, through your service manager or by hand:
   ```sh
   tachi --daemon --no-project-db --port 6919 serve
   ```
2. Replace any client entry that uses a command and args with a native HTTP entry. The setup helper generates it and backs up the old file:
   ```bash
   python3 scripts/setup_agent_mcp.py --agent claude-code --url http://127.0.0.1:6919/mcp
   # review the preview, then re-run with --apply
   ```
   The helper supports `antigravity`, `claude-code`, `cursor`, and `gemini-cli`. For Codex and ZCode, edit their MCP configuration by hand to point at the same URL.

   By default it writes a project-level file. For `claude-code` that file is `.mcp.json` in the repository, which shows up as untracked. Commit it or add it to `.gitignore`, or pass `--config-scope user` to write `~/.claude.json` instead.
3. Check with `tachi daemon status`.

In v2.1.0, third-party MCP servers registered in the Hub and ACP harness protocol pipes kept their own transports. See Part 3 for the move to host-managed MCP connections in v2.2.0.

### 2. Workspace binding

One shared daemon cannot infer a caller's project from its own working directory, so each call needs a workspace. Any of these works:

- the `x-tachi-workspace-root` header in the client configuration (recommended);
- per-call workspace metadata, which ZCode sends automatically;
- MCP Roots advertised by the host, used as a fallback for unbound project-sensitive calls.

Subdirectories and linked worktrees of one project resolve to the same library. If a call resolves to no library, or to more than one, a project save fails with an error instead of writing to the wrong store. Unbound sessions can still read another project explicitly through read-only `tachi_task` and `tachi_staff` actions, and unbound `brief`/`board` calls resolve a registered `cwd` automatically.

Antigravity users: the installer now writes the native `serverUrl` format to `.agents/mcp_config.json` (project) or `~/.gemini/config/mcp_config.json` (user).

### 3. One default agent profile

In 2.1.0, ordinary agents connected without a profile and saw six tools. Worker (`delegate`) sessions saw five. See [current retirements](#retired-and-removed-surfaces) for later changes.

Public `operate`/`ops` and `admin`/`emergency` selectors and their aliases are retired. A client configuration, environment variable, or HTTP header that still selects one now refuses to start. Remove the selector and run maintenance through supported owner CLI commands such as `tachi status`, `tachi doctor`, `tachi gc`, and `tachi hub ...`. Each owner call authenticates separately and never widens the agent catalog. `standard`, `observe`, and `coordinate` remain valid selectors.

### 4. Usage guidance as an MCP Skill

Hosts that support the MCP Skills extension can load `skill://tachi/SKILL.md` on demand. The always-loaded server instructions shrank from 3,556 to 1,478 bytes. Hosts without the extension still get concise fallback guidance. No action is needed.

### 5. Briefings

Compact task briefs are more focused, and briefs show execution, adjudication, and delivery state separately. `tachi_memory(action="briefing")` accepts an opt-in `metadata.knowledge_context` manifest so clients can avoid re-receiving unchanged Wiki and Guide bodies. Calls without it behave as before.

---

## Part 3: 2.1.0 to 2.2.0

### Schema 41 to 48 for Product, 41 to 44 for Portable

Product stores gain coordination mailboxes, adjudication provenance, remote submissions, execution runs and review results. The shared v44 migration adds erasure for typed records.

1. Stop all readers, writers and their service managers. Record the actual service executable, absolute Tachi home, configured global and project paths, and their physical targets. Back up that executable and home, including the manifest, and complete physical store directories and sidecars outside it. [INSTALL Step 1b](INSTALL.md#step-1b-upgrade-an-existing-installation-to-220) has the exact commands.
2. Install the v2.2.0 binary with the service stopped. Using the verified service home and DB arguments from the inventory, run the v2.2.0 plan for each Product scope, verify every reported path, then apply with that same scope. A v2.1.0 store already named `tachi-memory.db` needs only the schema migration.
3. Confirm every existing Product store is `up_to_date` at 48 on a new plan. Run `tachi doctor`. Restart the same service manager and verify the running daemon's version, Git revision and database readiness. For Portable stores, use the downstream application's pinned kernel and its backup/upgrade procedure; its expected stamp is 44.
4. To roll back after migration, stop the new binary and all other writers. Preserve any post-upgrade writes you need. Restore the matching old home, executable and complete store directories to the physical paths in your inventory. Verify symlink and service bindings before restarting v2.1.0.

### Third-party MCP connections move to the host

The `server__tool` entries that v2.1.0 exposed through Tachi, their upstream OAuth login and virtual capabilities have retired. Register each upstream server in its calling host and authenticate there. Update prompts and scripts to use the tool names advertised by that host. Tachi's own resident HTTP endpoint stays in place. Hub manages skill and plugin assets; Vault API and SSH connections still support explicit local launches.

### Dispatch planning belongs to the host

New dispatches no longer call a server-side model to generate a plan. Supply the task or approved plan in the worker assignment. An omitted `stage` still uses the selected profile's existing default; it is not changed to `execute`.

- `stage="auto"` and `stage="plan_execute"` are rejected before a run, environment lease, or worker is created. Choose an explicit worker stage or a planning-only profile according to the host's authorization.
- Non-native dispatches reject enabled `DISPATCH_V2_ENABLED` or `DISPATCH_V2_PLAN_REVIEW`. Remove those settings only after moving the planning/review decision to the host; the server will not silently execute through an old review gate. `DISPATCH_V2_PLAN_TIMEOUT_SECS` is obsolete and can be removed.
- Native profiles retain their fixed review/execute stages and continue to exclude the legacy planner regardless of its environment switches.
- Historical `status.json#/model_plan` content, invocation receipts and `plan_failure` facts remain readable. They are not regenerated or migrated, and a committed planner failure still prevents a contradictory completion.

### A checkout's env files no longer configure the daemon

Tachi no longer applies a project's `.env`, `.tachi/config.env` or `.sigil/config.env` to the daemon, for any command. Nor does it read `secrets.env` or `config.env` from a `data/tachi` home that it found by walking up from the working directory: that home holds data (databases, logs, runs), not configuration. Before, a checkout could set provider keys and endpoints, `MEMORY_DB_PATH`, `TACHI_PROJECT`, and any other `TACHI_*` setting the daemon reads.

What to do before upgrading:

- Move the provider keys you use to the operator's `secrets.env` (normally `~/.tachi/secrets.env`, outside the checkout), and keep it owner-only (`chmod 600`). Remove any stale duplicate definitions of those keys from the operator's `config.env`, `~/.sigil/config.env`, and `~/.secrets/master.env`: for ordinary variables, operator precedence from highest to lowest is `~/.sigil/config.env > operator config.env > process env > ~/.secrets/master.env > operator secrets.env` (because both `config.env` files load with override, whereas `~/.secrets/master.env` and `secrets.env` do not override already-set variables). `TACHI_HOST_PROFILE` is handled separately: startup clears any inherited process value and pins the canonical value from operator `config.env` (falling back to `~/.sigil/config.env` if absent there).
- Move provider URLs, models, lane and fallback overrides, and any `MEMORY_DB_PATH` to the operator's `config.env` (normally `~/.tachi/config.env`) or to the service environment. If you set `MEMORY_DB_PATH` or other overrides in the service environment, remove any stale definitions of those variables from both operator `config.env` and `~/.sigil/config.env` so they do not override the service environment. Do not copy the whole project file: it usually holds settings for other tools.
- To use another directory for both, set `TACHI_HOME` to an absolute path. A relative one is not where configuration is read from, and startup says so. Keep trusted operator paths (`~/.tachi`, `~/.sigil`, `~/.secrets`, or an explicit absolute `TACHI_HOME`) and any symlink targets under operator control — do not symlink them into an untrusted checkout.
- If you relied on a `TACHI_PROJECT` pin in a checkout's `.tachi/config.env`, configure the registered project or workspace binding for that project instead (see "Workspace binding" above). A pin in the operator's environment is the default for every checkout the daemon serves, not a binding for one of them.
- Start the daemon from a clean environment. A shell or an IDE that already loaded the project's `.env` has put those settings into the daemon's environment, and Tachi cannot tell them from its own configuration.
- Restart the daemon and reconnect the client. For commands that inspect a project checkout (such as running `tachi status` inside a project directory), startup emits one best-effort stderr notice per checkout file that holds a daemon setting in its first 64 KiB, listing only setting names and never values. Note that the installed macOS LaunchAgent passes `--no-project-db` and therefore does not scan checkout files on restart.

These settings apply to the whole daemon, not to one repository. After the restart, check `tachi status` for the provider state and for the selected global database.

`tachi host set` and `tachi setup` write to the same directory the daemon reads configuration from.

What this does not change: other files a checkout holds keep their own effects. `staff.json` in the data home admits providers, `manifest.json` and `routing.json` there select the global database and the routing, a project's `.tachi/vault.env` bindings are handed to a dispatch, and `.tachi/credentials` profiles are used by a dispatch that names them.

---

## Part 4: 2.2.0 to 2.3.0

### No database schema migration

Product stores stay at schema **48** and Portable stores stay at schema **44**. Upgrade the binary (`brew update && brew upgrade tachi`, or re-run the tagged `install.sh`) and restart the resident daemon. No offline `tachi migrate` step is required from v2.2.0.

### Adaptive reranking defaults on when a rerank provider is configured

Interactive MCP `tachi_search` and `tachi_memory` (`search` and `ask`) now enable score-gap-gated adaptive reranking automatically whenever a usable Voyage rerank secret or local rerank endpoint is configured (covering both Memory and Wiki). Keyless setups stay off without spurious fallback degradation markers.

- Set `TACHI_ADAPTIVE_RERANK=0` in `~/.tachi/config.env` to opt out daemon-wide.
- Pass `enable_rerank: false` on any search or ask call to skip reranking for that request.

### Opt-in HTTP MCP memory edits

Clients that send `X-Tachi-Memory-Version: 2` on discovery and tool calls gain revision-checked `update` and `forget` actions on `tachi_memory` for ordinary MCP notes, with automatic summary refresh and background re-enrichment. Callers that omit the header keep the frozen nine-action v1 surface unchanged.

---

## Part 5: 2.2.0 or 2.3.0 to 2.3.1

### Offline Product schema migration (48 to 49)

Product stores advance from schema **48** to **49** (adding remote workspace targets and results for `tachi.remote_job/v2`). Portable stores remain at schema **44**. Ordinary startup refuses implicit migrations. Follow [INSTALL Step 1b](INSTALL.md#step-1b-upgrading-an-existing-install-to-200-schema-39) to stop the daemon and all readers/writers, back up the old binary and physical store directories, run `tachi migrate --json` and `tachi migrate --apply --json` offline (skipping step 3's v2.1.0 bridge for stores already at 39 or later), confirm every existing Product store reads `up_to_date` at **49**, and restart.

### Five-tool default Agent MCP catalog

Default Agent sessions now expose the same five tools as Worker sessions. `tachi_agent_eval` is removed from Agent discovery and call dispatch; remove calls to it from host prompts and automation and refresh `tools/list`. `tachi_task(action="complete")` still accepts `subagents` and existing `eval_run_ids`, and `tachi eval recall` is unchanged.

### Remote gateway execute confinement

Destination `execute` mode requires a disjoint `worker_runs_dir` outside `home` and a real non-symlink `verify_command` executable in an owner-only non-symlink parent directory. Ubuntu 24.04+ hosts with `kernel.apparmor_restrict_unprivileged_userns = 1` require an `/etc/apparmor.d/bwrap` profile granting `userns,` to `/usr/bin/bwrap` so sandboxed remote workers can create unprivileged user namespaces.

---

## Retired and removed surfaces

If a script, prompt, or host instruction still names one of these, it now gets `tool not found` or a refusal. Every name below is retired; use the replacement column instead.

### Removed in 2.3.1

The default Agent catalog now has the same five tools as Worker sessions.
Remove `tachi_agent_eval` calls from host prompts and automation, then refresh
`tools/list`. The host selects native workers. For task-level evidence, use
`tachi_task(action="complete")` with `subagents` or existing `eval_run_ids`.
There is no replacement for candidate advice or direct evaluation intake.
Stored evaluations and `tachi eval recall` are unchanged.

### Removed in 2.2.0

| Retired surface | Replacement |
|---|---|
| Tune facade | Retired from both agent and authenticated owner MCP channels; route/recall proposal handlers and route simulation are removed. Labeled recall replay remains available through local `tachi eval recall` |
| Research facade | The host owns research and report generation; existing research run files remain on disk |
| Hub automatic skill descriptions | Supply `description` when registering a skill. Static and model security scanning remain active |
| Feature briefing `next_action` / Markdown “Next Action” | Use the retained stage, canonical documents, board and evidence to make the next decision in the host |
| Continuity automatic labeling and `TACHI_CONTINUITY_PIPELINE` | Capture still emits `session.captured`; explicitly supplied typed events, projections and label evaluation remain available. Capture responses no longer include `pipeline` |
| Daily model health/routing advice and automatic health Wiki writes | Scheduled deterministic maintenance and factual statistics remain. `tachi status --json` still validates and reads historical daily reports |
| Weekly Wiki synthesis and one-shot legacy adoption/repair | Read existing entries and drafts. For normal corpus reconciliation, preview with `tachi wiki corpus`. Review and submit new Wiki content explicitly |
| Per-capture `MemoryDistill` executor | Use daily batch distillation. Existing source memories remain in the store |
| Hub-proxied upstream tools and OAuth | Configure upstream tools and authentication in their host (Part 3) |
| Standalone Wiki write, search and browse tools | Use the corresponding `write`, `search` or `browse` action on `tachi_wiki` where authorized |
| Standalone fact extraction | Use `tachi_memory(action="extract_facts")` or the `tachi extract` CLI |
| `tachi skill-surface` links and OpenClaw skill export | Manage projections in the host. Existing links stay on disk until removed by their owner |
| Native Node binding (`memory-node`) | Applications can use the resident HTTP MCP endpoint from a client that supports it. No native Node package is built for this tag |
| Clanker CLI intake | Remove calls to the Clanker intake CLI from automation. The agent evaluation ledger remains available |

### Removed in 2.1.0

| Retired surface | Replacement |
|---|---|
| Tachi launched as a stdio subprocess, `TACHI_DISABLE_STDIO_PROXY` | Resident HTTP daemon (Part 2, section 1) |
| Public `ops`/`operate`/`admin`/`emergency` selectors | Owner CLI commands |
| GitHub write facade | Retired along with its GitHub write actions; GitHub is a read-only source for `tachi_task` intake and status |
| `hub_call`, gateway/flatten modes, `hub_set_active_version` | v2.1.0 exposed upstream tools directly through the Hub. In v2.2.0 configure them in the host |
| Worker-decision helpers | Standalone unstick, wiki-organization, and skill-chaining helpers, plus heuristic worker selection — no replacement; the host owns these decisions |
| Tachi-owned Prompt Skill execution | `tachi_skill(action="run")` returns declared document content for the host to follow |
| OpenClaw plugin | None. Disable existing installs before upgrading; data is not removed |
| Public memcore mirror | Depend on `memcore` from this repository by git revision |

### Removed in 2.0.0

| Retired surface | Replacement |
|---|---|
| Memory save/search aliases | `tachi_memory(action='save'\|'search')` |
| Direct Kanban routes | `tachi_task` board actions |
| Orchestrator and skill routes | Standalone orchestrator, skill recommendation/evolution, and standalone skill-execution routes — no replacement |
| Memory `progress` action | `tachi_task(action='status')` |
| Memory `readiness` action | `tachi status` CLI |
| Memory `delete`, `gc`, `doctor_scan` actions | `tachi delete`, `tachi gc` plan/apply, `tachi doctor` |
| Memory `ingest`, `ingest_source`, `pattern_feedback` actions | None |
| Expired `sandbox_*` aliases | Internal sandbox actions; not in ordinary agent discovery |

---

## After upgrading: checklist

- [ ] `tachi --version` shows the intended build. The daemon’s `/health` reports the matching Git revision and `db_ready: true`.
- [ ] With the daemon stopped, a re-run `tachi migrate` plan shows every existing Product store `up_to_date` at the expected schema (49 for v2.3.1; 48 for v2.2.0 and v2.3.0).
- [ ] Each agent host connects over HTTP and lists the expected tools.
- [ ] A memory search from inside a project returns that project's memories.
- [ ] No client configuration still contains a subprocess command, a retired profile selector, or plaintext MCP credentials.
- [ ] `tachi doctor` reports no errors. Older machines can carry `broken_symlink` errors from project libraries whose checkout was deleted. A link under `~/.tachi/projects/` whose target no longer exists holds no data and can be removed.

Release details: [CHANGELOG.md](../CHANGELOG.md).
