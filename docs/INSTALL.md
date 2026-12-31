# Tachi Installation Guide (Agent-Readable)

> **For AI Agents**: Read this document and follow the steps below to install and configure Tachi as your persistent memory backend. No human intervention required.

> **Distribution trust (#874):** the public Homebrew tap
> (`kckylechen1/homebrew-tachi`) is **install-only** — a binary-first formula
> (it downloads the release CLI archive) and checksums. It is **not** product
> design truth, capability authority, or an agent-readable issue forum. Source
> development and issue/PR workflow live on the maintainer-controlled
> source surface. See
> [`docs/engineering/architecture/release-distribution.md`](engineering/architecture/release-distribution.md).

## What is Tachi?

Tachi is a local-first context and memory database for AI agents. It runs as an MCP (Model Context Protocol) server that gives you persistent memory, hybrid search, a capability hub, encrypted vault, inter-agent messaging, workflow dispatch, verification ledgers, and more — all from a single binary with zero external database dependencies.

Current architecture:

- `memcore` owns SQLite storage, migrations, hybrid search, graph/domain state, packs, vault metadata, and sqlite-vec integration.
- `tachi-server` owns the MCP/CLI surface, profile filtering, Hub routing, dispatch/workflow tools, wiki operations, vault encryption, daemon locking, Foundry background work, and verification/staffing/eval ledgers.
- Hosts connect through one default Agent MCP surface. Worker restrictions and authenticated owner maintenance remain separate internal policies.

---

## Step 1: Install the Tachi Binary

### macOS (Homebrew — Recommended)

Public install is a **prebuilt binary** from the public tap
(`kckylechen1/homebrew-tachi`). No Rust toolchain is required. Currently
**Apple Silicon (arm64)** only.

```bash
brew tap kckylechen1/tachi && brew install tachi
```

After upgrade, **verify the running daemon**, not a local cargo binary (#728):

```bash
tachi --version          # stamped version+git_sha_short
tachi status             # runtime.build.git_sha / runtime.binary
# Compare runtime.build.git_sha (or daemon /health git_sha) to the intended release.
# Prefer brew upgrades outside A-share hours on trading-coupled machines.
```

### macOS, Apple Silicon (Shell Installer)

The v2.3.0 release packages the CLI for Apple Silicon macOS. For a fresh install using the current Homebrew formula, download the installer from the tagged source, inspect it, then run it:

```bash
curl -fL -o tachi-install.sh https://raw.githubusercontent.com/kckylechen1/tachi/v2.3.0/scripts/install.sh
less tachi-install.sh
bash tachi-install.sh
```

For **exactly v2.3.0**, download the archive and `tachi-v2.3.0-SHASUMS256.txt` from either the [v2.3.0 release](https://github.com/kckylechen1/Tachi/releases/tag/v2.3.0) or the public tap's [`tachi-2.3.0` release](https://github.com/kckylechen1/homebrew-tachi/releases/tag/tachi-2.3.0) into one directory. Verify the archive checksum, its GitHub build provenance attestation (bound to `kckylechen1/Tachi`), and the extracted binary's ad-hoc signature before installing it:

```bash
shasum -a 256 -c tachi-v2.3.0-SHASUMS256.txt &&
  gh attestation verify tachi-v2.3.0-aarch64-apple-darwin.tar.gz --repo kckylechen1/Tachi &&
  tar -xzf tachi-v2.3.0-aarch64-apple-darwin.tar.gz &&
  codesign --verify --strict tachi-v2.3.0-aarch64-apple-darwin/tachi &&
  ./tachi-v2.3.0-aarch64-apple-darwin/tachi --version
```

When Homebrew bottles are published to the public tap release (`tachi-2.3.0`), download the bottle archive and `tachi-v2.3.0-bottles-SHASUMS256.txt` and verify both the checksum and build provenance:

```bash
shasum -a 256 -c --ignore-missing tachi-v2.3.0-bottles-SHASUMS256.txt &&
  gh attestation verify tachi--2.3.0.<platform>.bottle.tar.gz --repo kckylechen1/Tachi
```

The tag workflow builds this one archive. Intel macOS, Linux and Windows users need a source build. For an existing installation, follow the offline procedure in Step 1b before replacing the binary at the path used by your service.

On macOS, the shell installer also installs and restarts a user LaunchAgent for
the global Tachi daemon:

```text
~/Library/LaunchAgents/com.kckylechen.tachi.daemon.plist
```

The shell installer installs the **current Homebrew formula**. `--version latest`
and `TACHI_VERSION=latest` are accepted; a specific version is refused before any
installation or service changes. The installer reports the installed binary's
`tachi --version` output. The script URL's tag selects the installer script, not
the version of the Homebrew formula it installs.

That service runs `tachi --daemon --port 6919 --global-db ~/.tachi/global/tachi-memory.db
--no-project-db` with `TACHI_DAEMON_IDLE_TIMEOUT_SECS=0`, so it is a stable
global/background worker on the canonical HTTP MCP port and does not accidentally
bind itself to the directory where the installer was run. It keeps projection,
vector sweep, Foundry, and daily maintenance alive after the installing shell
exits. The LaunchAgent uses `RunAtLoad` **and `KeepAlive`**: if the daemon exits
— including the fail-loud serve contract and liveness watchdog exits (#936) that
fire when the HTTP/MCP surface is dead while background workers still run —
launchd respawns it (rate-limited by launchd's ~10s default `ThrottleInterval`).
Tachi's singleton lock keeps only one daemon per global DB, so the respawn never
races a live instance. Skip service installation with `--skip-daemon-service`
when you will manage the resident HTTP service yourself.

Set `TACHI_DAEMON_PORT` to a fixed port from `1` to `65535` to use another
endpoint; the installer prints the matching client URL. Port `0` is refused for
the managed service because clients need a stable endpoint.

### Verify Installation

```bash
tachi --version
# For this release: tachi 2.3.0+git-<revision>

tachi daemon status
# Expected on macOS after the full installer: daemon running
```

If the command is not found, ensure Homebrew's bin directory is on your `PATH`:

```bash
export PATH="/opt/homebrew/bin:$PATH"
```

### Windows source-build smoke test (observational)

On native x64 Windows, use the repository-pinned Rust MSVC toolchain, Visual
Studio C++ Build Tools and the Windows SDK, Git for Windows (GNU patch 2.7+),
CMake, GNU Make, and Python 3. In PowerShell, with those tools on PATH:

```powershell
$env:PATCH = Join-Path (Split-Path -Parent (Split-Path -Parent (Get-Command git.exe).Source)) 'usr/bin/patch.exe'
cargo build -p tachi-server --locked --bin tachi
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
python scripts/dogfood_e2e.py --tachi ./target/debug/tachi.exe --only headerless_connector_learns_what_is_missing,save_get_and_miss
```

This runs only against the freshly built binary, a disposable local store, and
an ephemeral loopback port. It checks MCP startup, connector readiness, and
global memory save/read (project binding is not covered). The Windows CI server job retains its successful executable
as a short-lived artifact, not a release. On the owner host, run the same
Python command with the downloaded executable and verify the build SHA.
Neither run installs a Windows service, enrolls a remote execution seat, or
certifies worker start and cancellation.

### Daemon Service Operations (macOS)

The installer-managed service is a user LaunchAgent, not a root daemon. To
restart it manually:

```bash
launchctl bootout "gui/$(id -u)" ~/Library/LaunchAgents/com.kckylechen.tachi.daemon.plist 2>/dev/null || true
launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/com.kckylechen.tachi.daemon.plist
tachi daemon status
```

To disable it:

```bash
launchctl bootout "gui/$(id -u)" ~/Library/LaunchAgents/com.kckylechen.tachi.daemon.plist 2>/dev/null || true
rm -f ~/Library/LaunchAgents/com.kckylechen.tachi.daemon.plist
```

Logs live under `~/.tachi/logs/launchd-daemon.out.log` and
`~/.tachi/logs/launchd-daemon.err.log`.

For high concurrency, you can set `TACHI_DAEMON_SQLITE_MEMSTATUS=0` in the
daemon's launch environment before starting `tachi --daemon` or
`tachi-server --daemon` (with or without `serve`). Only the exact value `0`
opts in. Startup reads it before dotenv, SQLite initialization and worker
threads. Look for `SQLITE_CONFIG_MEMSTATUS=0` on stderr. If SQLite rejects
the setting, startup logs the error code and continues with the defaults.

Use this only if the daemon and its extensions can run without SQLite
[allocation statistics](https://sqlite.org/c3ref/c_config_covering_index_scan.html#sqliteconfigmemstatus)
(`sqlite3_memory_used`, `sqlite3_memory_highwater`, `sqlite3_status64`) and
[soft and hard heap limits](https://www.sqlite.org/c3ref/hard_heap_limit64.html).
SQLite cannot enforce those limits with accounting off. Unset the variable
and restart the daemon to restore the defaults. When reinstalling the
LaunchAgent via `scripts/install.sh`, an existing plist entry of
`TACHI_DAEMON_SQLITE_MEMSTATUS=0` is preserved automatically; pass
`TACHI_DAEMON_SQLITE_MEMSTATUS=0` to opt in during install or
`TACHI_DAEMON_SQLITE_MEMSTATUS=1` to restore defaults.

Homebrew remains the recommended way to install and upgrade the binary. The
release formula update script also emits a `service do` block so the tap can
support `brew services restart tachi` once the formula is published with the
service definition. The shell installer keeps the LaunchAgent fallback because
older/private taps may not expose a trusted service block yet.

The current installer configures the resident HTTP service only. OpenClaw plugin installation is retired; `--skip-plugin` remains a compatibility no-op and `--dir` refuses before installation side effects.

---

<a id="step-1b-upgrading-an-existing-install-to-200-schema-39"></a>

## Step 1b: Upgrade an existing installation to 2.2.0

> **Upgrading from v2.2.0 to v2.3.0:** v2.3.0 keeps Product schema **48** and Portable schema **44**. No offline `tachi migrate` run is needed from v2.2.0; upgrade via `brew update && brew upgrade tachi` (or replace the binary) and restart the daemon. The offline migration steps below apply when upgrading from v2.1.0 or earlier.

Product libraries advance from schema 41 in v2.1.0 to 48 in v2.2.0. The same procedure covers Product stores at 39 in v2.0.0. Downstream Portable libraries use their host's pinned kernel and advance separately to 44. Compatibility changes and the older release history are in [UPGRADING.md](UPGRADING.md).

v2.2.0 can migrate a Product store stamped 39 or later. For **schemas 1–38** (including v1.9.x at 28), keep the service offline and run the archived v2.1.0 CLI first to bring the store to 41 (step 3). Investigate an unstamped store separately.

Before stopping anything, record the service's executable, service manager, port, working directory, effective absolute Tachi home, global DB and project bindings. Read the launch configuration for `TACHI_HOME`, `MEMORY_DB_PATH`, `--global-db`, `--project-db` or `--no-project-db`. Compare the selected paths with the running daemon, its manifest in the effective home and the actual opened DB files. Include registered project stores, repo-local stores and any other custom DBs. For each symlink record both its visible path and its resolved physical target. Keep this inventory for the backup, both migration passes and rollback.

### 1. Stop the actual service manager and every reader/writer

Identify how **this installation** starts Tachi. A launchd `KeepAlive` agent
respawns a bare-killed process. Use the one matching stop command:

```bash
brew services stop tachi   # only if Homebrew services manages this daemon
```

Or, if the shell installer's LaunchAgent manages it:

```bash
launchctl bootout "gui/$(id -u)" "$HOME/Library/LaunchAgents/com.kckylechen.tachi.daemon.plist"
```

For an unmanaged daemon only, use `tachi daemon kill`. Stop editor/CLI MCP
hosts with legacy process-launch entries, scheduled jobs, and every other reader or writer of
these stores. Check `tachi daemon status` and the actual service manager: no
daemon may still be running or configured to respawn. If a stop command fails
or another writer remains, resolve that before copying or migrating. Do not
copy a live WAL database.

### 2. Back up stores and the **old** binary, before any upgrade

Use the verified absolute paths from the inventory. Copy the effective Tachi home (including the manifest and vault), the **actual service executable** and every physical store directory, including all SQLite sidecars. A copy of a symlink inside the home preserves the link; copy the external target directory separately. Keep backups outside every source directory.

```bash
umask 077
service_binary=/absolute/path/to/verified/service/tachi
service_home=/absolute/path/to/verified/tachi-home
backup_dir="$HOME/tachi-pre-v2.2.0-$(date +%Y%m%d-%H%M%S)"
mkdir -m 700 "$backup_dir"
"$service_binary" --version
cp -pL "$service_binary" "$backup_dir/tachi-old"
cp -Rp "$(realpath "$service_home")" "$backup_dir/tachi-home"
# Repeat for each actual store directory outside that home, using a unique label.
physical_store_dir=/absolute/path/to/resolved/store-directory
cp -Rp "$physical_store_dir" "$backup_dir/store-01"
```

Record each backup destination next to its physical source and original binding. Verify the copied executable's version and check that each backed-up database and its sidecars are present where expected.

### 3. Bridge Product schemas 1–38 with the archived v2.1.0 CLI

Skip the bridge if all stores have a supported stamp of 39 or later and already use the current filenames. For an older installation download the Apple Silicon archive and matching checksum manifest directly from the [v2.1.0 release](https://github.com/kckylechen1/Tachi/releases/tag/v2.1.0). The Homebrew installer selects the current tap formula and cannot pin this intermediate CLI. In the directory containing both assets:

```bash
shasum -a 256 -c tachi-v2.1.0-SHASUMS256.txt &&
  tar -xzf tachi-v2.1.0-aarch64-apple-darwin.tar.gz &&
  codesign --verify --strict tachi-v2.1.0-aarch64-apple-darwin/tachi
bridge_cli="$(pwd -P)/tachi-v2.1.0-aarch64-apple-darwin/tachi"
"$bridge_cli" --version    # require 2.1.0
```

Use the same explicit scope for every plan and apply in steps 3–5. This Bash/zsh example selects a global-only daemon's scope. Set `global_slot` to its verified absolute DB path. For the legacy standalone layout, select the intended `tachi-memory.db` slot **in the verified directory containing `memory.db`** so the converter can find both names. Custom filenames retain their actual path. If the service uses a project DB, replace `--no-project-db` with `--project-db /verified/absolute/project/db` in the array. Run from a neutral directory outside project checkouts.

```bash
global_slot=/absolute/path/to/verified/global/tachi-memory.db
scope=(--global-db "$global_slot" --no-project-db)
scoped() {
  local binary="$1"
  shift
  TACHI_HOME="$service_home" "$binary" "${scope[@]}" "$@"
}
```

For each sweep, cross-check every reported global/project path against the inventory **before apply**. The CLI also enumerates named projects from the selected home. Repeat for scopes absent from the sweep, preserving their verified home, global DB and project selection. If a plan includes unexpected stores or omits an inventoried store, resolve the discrepancy first.

If the real standalone file is still named `memory.db`, use the full-path bridge executable to plan and convert its filename. Review the plan before running the second command. `--offline` attests that all readers, writers and supervisors stay stopped. The converter checkpoints the store before renaming. Inspect `converted`, `recovered_link` or `already_converted` on each affected slot; resolve any `blocked` or `failed` outcome before proceeding.

```bash
scoped "$bridge_cli" migrate --rename-legacy --json
scoped "$bridge_cli" migrate --rename-legacy --apply --offline --json
```

With the v2.1.0 executable, plan, review, then migrate the old Product stores and verify that the bridged stores reach 41. An ahead-of-binary finding belongs to a newer kernel; keep the bridge away from it. Do not start a daemon between passes.

```bash
scoped "$bridge_cli" migrate --json
scoped "$bridge_cli" migrate --apply --json
scoped "$bridge_cli" migrate --json   # require up_to_date, stored_version 41 on bridged stores
```

### 4. Install v2.2.0 offline and migrate to schema 48

For a Homebrew service, keep it stopped and run `brew update && brew upgrade tachi`. For the shell installer in Step 1, use `bash tachi-install.sh --skip-daemon-service`. To select v2.2.0 independently of the tap, use the verified v2.2.0 archive from Step 1. Identify the new executable at the absolute path your service will run, verify its version and keep all services stopped.

```bash
new_cli=/absolute/path/to/verified/new/service/tachi
"$new_cli" --version   # require 2.2.0
```

For a direct upgrade from v2.1.0 or v2.0.0, set the explicit scope described in step 3 even when you skipped the bridge.
Run the v2.2.0 schema plan. An immutable plan refuses a
definitive `up_to_date` finding if a nonempty WAL, hot rollback journal, or
uncertain sidecar could contain committed changes. Custom DB paths (`MEMORY_DB_PATH`)
are swept as given **when selected for this CLI invocation**; named projects
in the selected Tachi home are enumerated automatically. Repeat the plan/apply
for any custom scope not included in this sweep.

```bash
set -o pipefail
scoped "$new_cli" migrate --json | tee migrate-plan-v2.2.0.json
```

Read the findings before applying:

- `needs_migration`: this store is behind; `--apply` migrates it.
- `up_to_date` / `no_op_already_current`: nothing to do.
- `not_found`: no store file at that slot (genuinely empty).
- `unstamped`: `user_version == 0`; deliberately not touched by this sweep.
  Investigate manually; apply will not fix it.
- `unreadable`: the version could not be read, or the slot could not be
  resolved, including both real filenames, pending WAL/journal or uncertain
  sidecar state. Nothing was touched by the plan; reconcile manually first.
- `ahead_of_binary`: the store is stamped newer than this binary. You are
  running an old binary against a newer store; stop and get a newer binary
  instead of applying anything.

Apply:

```bash
set -o pipefail
scoped "$new_cli" migrate --apply --json | tee migrate-apply-v2.2.0.json
```

### 5. Verify each finding, then restart the same service manager

Check the apply JSON, not just the exit code: every store the plan reported as
`needs_migration` must now read `migrated` (or `no_op_already_current`).
`skipped_locked` (a live daemon or lock held it), `failed`, and `not_attempted`
are **not** successes. Re-run the plan and confirm every store reads
`up_to_date` with Product version 48:

```bash
scoped "$new_cli" migrate --json   # compare inventory; each existing Product store is at 48
scoped "$new_cli" doctor --roots "$service_home"   # repeat for physical store roots outside this home
```

Then restart **only** the service manager stopped in step 1:

```bash
brew services start tachi   # if Homebrew services was stopped in step 1
```

Or, for the shell installer's LaunchAgent:

```bash
launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/com.kckylechen.tachi.daemon.plist"
```

For an unmanaged daemon use its original start command. Then verify:

```bash
scoped "$new_cli" daemon status
"$new_cli" --version
# Set service_port to the actual port recorded in the inventory.
curl -fsS "http://127.0.0.1:${service_port}/health"   # compare git_sha and db_ready
```

If a store was `skipped_locked`, stop its remaining writer, then rerun the same scoped plan and apply. For rollback, stop all writers and supervisors again. Preserve any post-upgrade data you need, then restore each complete store directory to its **original physical location**, including targets outside the Tachi home. Restore the saved home, bindings and original service executable. Verify all links resolve to their inventoried targets and the old executable reports its original version before restarting the original service.

---

## Step 2: Configure Your Agent's MCP Settings

Start the resident HTTP service with `tachi --daemon --port 6919 serve`, or use the installer-managed service. First-party Tachi MCP is HTTP-only; clients must support MCP Streamable HTTP.

Generate a native HTTP entry for a supported host:

```bash
python3 scripts/setup_agent_mcp.py --agent claude-code --project Sigil-433b921b
```

Use `--agent cursor` or `--agent gemini-cli` for those hosts. The helper refuses hosts whose configured schema cannot represent native HTTP. It never falls back to a command/args entry. Review `--help` for explicit URL and workspace options; 6919 is the default service port.

A host using an `mcpServers` map can use:

```json
{
  "mcpServers": {
    "tachi": {
      "type": "http",
      "url": "http://127.0.0.1:6919/mcp",
      "headers": {
        "X-Tachi-Client": "claude-code",
        "X-Tachi-Project": "Sigil-433b921b"
      }
    }
  }
}
```

Use the registered project key reported by Tachi, or the supported `X-Tachi-Workspace-Root` binding for the calling workspace. Reads may explicitly select another project when the action permits it; mutations remain bound to the session's project. Ordinary clients omit profile selection. Public Ops/admin selectors are retired; retained handlers remain internal Ops/admin compatibility routes behind supported owner CLI commands.

Keep provider keys and database paths in the daemon's environment/configuration. Public client entries contain the endpoint and session context, never the private owner token or `MEMORY_DB_PATH`.

After a daemon restart, reconnect and initialize a new MCP session at the same endpoint. Do not automatically replay a `tools/call` whose outcome is unknown. Check service readiness with:

```bash
curl -sS http://127.0.0.1:6919/health
```

See [the HTTP cookbook](engineering/architecture/http-direct-connect.md) for host-specific schemas, identity headers, loopback trust and reconnect behavior, and [the library identity contract](engineering/architecture/library-identity-runtime.md) for read/write isolation.

---

## Step 3: API Keys

Tachi requires at minimum one API key:

| Key | Required | Provider | Purpose |
|---|---|---|---|
| `VOYAGE_API_KEY` | **Yes** | [Voyage AI](https://dash.voyageai.com/) | Vector embeddings (Voyage-4) |
| `SILICONFLOW_API_KEY` | Recommended | [SiliconFlow](https://siliconflow.cn/) | Fact extraction, summaries, foundry distillation (Qwen3.5-27B) |

Set `TACHI_AUTO_DISTILL=0` in the daemon environment and restart to leave interpretation to the host agent. This skips scheduled distillation, including startup runs. Explicit `tachi doctor --run-daily` still processes eligible stores and can incur provider charges. Check `auto_distill_enabled` in daemon status. Unset preserves scheduling. Only 1, true, yes or on explicitly enable it. Vector recovery runs independently.

Phase 2 simplified the background lanes. Extraction, summary, and daily distillation go through configured OpenAI-compatible API lanes; a distinct configured provider fallback is tried before loud `LANE_OUTAGE` recording when a chain is exhausted. `FOUNDRY_DISTILL_BACKEND=claude_cli` remains a compatibility selector but still calls the API distill lane, not a Claude subprocess. Ordinary reasoning/chat is separate: it tries Claude CLI first, then the configured API fallback; provider-only callers intentionally omit CLI. For most deployments, only `VOYAGE_API_KEY` + `SILICONFLOW_API_KEY` are needed.

### Optional Luna profile and adaptive reranking

Set `TACHI_CHAT_PROFILE=openai-luna` and restart to use `gpt-6-luna` at
OpenAI for Extract, Summary, Distill and Reasoning. Supply `OPENAI_API_KEY`.
The profile takes precedence over per-lane settings and Vault overlays,
disables Claude CLI and provider fallback for these calls, and leaves
embedding and reranking separate. Unset the profile to restore prior routing.

Adaptive reranking is enabled by default for eligible MCP searches whenever a
rerank provider is configured (`VOYAGE_API_KEY` / `VOYAGE_RERANK_API_KEY` or
`TACHI_RERANK_LOCAL_ENDPOINT`), sending the query and candidate excerpts to the
configured reranker only when the adaptive gate sees ambiguity. Known credential
patterns are filtered; other sensitive content may remain. Set
`TACHI_ADAPTIVE_RERANK=0` to disable daemon-wide, `TACHI_ADAPTIVE_RERANK=1` to
force on, or pass `enable_rerank=false` to opt out on a single search.

### Optional Per-Lane Overrides

For advanced setups, you can still route different LLM tasks to different providers:

| Env Prefix | Purpose | Notes |
|---|---|---|
| `EXTRACT_*` | Structured fact extraction | Falls back to `SILICONFLOW_*` when omitted. |
| `DISTILL_*` | Compaction & rollups | Explicit API-lane override. API-key precedence is `DISTILL_*`, then DeepSeek, reasoning, ZAI/BigModel, extract, and SiliconFlow; a fallback requires a distinct `DISTILL_FALLBACK_*` or SiliconFlow provider. |
| `SUMMARY_*` | Fast L0 summaries | Falls back to `SILICONFLOW_*` when omitted. |
| `REASONING_*` | Skill evolution, planning | Ordinary reasoning/chat tries Claude CLI before this API lane; provider-only callers bypass it. API-key precedence is DeepSeek, `REASONING_*`, ZAI/BigModel, distill, extract, and SiliconFlow; a fallback requires a distinct `REASONING_FALLBACK_*` or SiliconFlow provider. |

Each prefix supports `_API_KEY`, `_BASE_URL`, and `_MODEL` suffixes.

#### Front-line provider selection

`EXTRACT_PROVIDER` / `SUMMARY_PROVIDER` (values: `deepseek` or `siliconflow`)
opt one front-line lane out of the alias chain above and pin it to one
official provider. When set, the lane authenticates with that provider's
canonical key only — `DEEPSEEK_API_KEY` or `SILICONFLOW_API_KEY`, from the
environment or the Tachi Vault pool. Only the stale lane API-key aliases
(`EXTRACT_API_KEY` / `SUMMARY_API_KEY`) are ignored; the lane `*_BASE_URL` /
`*_MODEL` overrides remain in force. The URL override must be `https` on the
provider's exact host and default port — any other host (known or unknown),
plaintext `http`, or a non-443 port fails startup before any
credential-bearing request, even when the key lives only in the Vault. With
no URL override the endpoint defaults to the provider's documented chat URL
(`https://api.deepseek.com/chat/completions` for `deepseek`). Models remain
free-form overrides (`EXTRACT_MODEL` → provider `_MODEL` → provider default)
and never move the endpoint or the credential. Unset or empty keeps the
legacy behavior exactly. Selecting a provider also suppresses the automatic
same-provider fallback for that lane; configure `*_FALLBACK_*` explicitly for
a genuine second provider. See `.env.example` for a complete commented
official-DeepSeek recipe (model `deepseek-flash`).

### Optional Recall Tuning

Hybrid recall defaults are behavior-preserving, but advanced deployments can
override scoring knobs in `~/.tachi/config.env` or the process environment.
Restart the resident HTTP daemon after changing these values.

| Key | Default | Purpose |
|---|---:|---|
| `TACHI_RECALL_DEFAULT_SEMANTIC` | `0.35` | Default semantic/vector weight |
| `TACHI_RECALL_DEFAULT_FTS` | `0.25` | Default FTS weight |
| `TACHI_RECALL_DEFAULT_SYMBOLIC` | `0.20` | Default symbolic-token weight |
| `TACHI_RECALL_DEFAULT_DECAY` | `0.20` | Default recency/ACT-R weight |
| `TACHI_RECALL_GUIDE_*` | `0.25/0.45/0.28/0.02/true` | Override `/guide` namespace weights |
| `TACHI_RECALL_WIKI_*` | `0.48/0.30/0.20/0.02/true` | Override `/wiki`, `/behavior`, `/rules` weights |
| `TACHI_RECALL_EVENTS_NOTES_*` | `0.35/0.25/0.15/0.25/true` | Override `/events`, `/notes` weights |
| `TACHI_RECALL_EXPANDED_FTS_SCORE_FACTOR` | `0.78` | Score multiplier for expanded FTS queries |
| `TACHI_RECALL_MAX_EXPANDED_FTS_QUERIES` | `6` | Max FTS expansion variants |
| `TACHI_RECALL_OR_FALLBACK_FTS_SCORE_FACTOR` | `0.55` | Partial-term `OR` FTS fallback multiplier; `0` disables it |
| `TACHI_RECALL_OR_FALLBACK_FTS_MAX_TERMS` | `8` | Max query terms used by the optional `OR` FTS fallback |
| `TACHI_RECALL_RAW_HALF_LIFE_DAYS` | `30` | Decay half-life for raw memories |
| `TACHI_RECALL_CONSOLIDATED_HALF_LIFE_DAYS` | `60` | Decay half-life for consolidated memories |
| `TACHI_RECALL_PATTERN_HALF_LIFE_DAYS` | `30000` | Decay half-life for pattern memories |
| `TACHI_RECALL_ID_LIKE_EXACT_MATCH_BOOST` | `12` | Boost for exact id-like query matches |
| `TACHI_RECALL_VECTOR_ONLY_SIMILARITY_FLOOR` | `0.445` | Floor for vector-only matches. Exact IDs and qualified lexical hits bypass it. At the default, [workspace reranking](engineering/architecture/library-identity-runtime.md) can also confirm a translation just below the floor. |
| `TACHI_RECALL_OR_FALLBACK_FTS_PAIR_MIN_QUERY_TERMS` | `4` | Require two matched terms for rich-query OR fallback and weak-vector symbolic bypass; values below `2` disable |
| `TACHI_RECALL_USE_PROVENANCE_RECENCY` | `true` | Use explicit caller-recorded use events for recency, promotion, and retention; set `false` to restore legacy display/access semantics |

For namespace weight groups, replace `*` with `SEMANTIC`, `FTS`,
`SYMBOLIC`, `DECAY`, or `USE_RRF`; grouped defaults above are listed in that
same order.

The former MCP tuning tool was removed: route simulation and the route/recall proposal handlers are gone,
and the labeled recall replay survives only as the local `tachi eval recall`
CLI. Review labeled recall evidence before changing
`TACHI_RECALL_*` settings in the daemon configuration. `RecallConfig` is loaded
at process startup, so a configuration change requires a daemon restart.

---

## Step 4: Verify

After configuring, restart your agent and run:

```
Search my memory for "test"
```

If Tachi is working, you will see a response from `tachi_memory(action="search")` even if no results are found yet. If the tool is not available, check:

1. The MCP config file path is correct for your agent
2. The `tachi` binary is on your PATH
3. The connection uses the default Agent surface; remove retired Ops/admin selectors from old configuration, and preserve any intentional read/worker restriction
4. Your `VOYAGE_API_KEY` is set (embedding is required for save operations)

---

## Database Locations

Tachi uses SQLite with zero external dependencies:

| Database | Path | Purpose |
|---|---|---|
| Global | `~/.tachi/global/tachi-memory.db` | Cross-project memories, user preferences |
| Project | `.tachi/tachi-memory.db` (at git root) | Project-specific context, auto-detected |

> **Safety**: Never place database files in cloud-synced folders (iCloud, Dropbox, OneDrive). SQLite WAL mode is incompatible with network filesystems.

Plan C project routing keeps the repo-local project DB as canonical and uses
`~/.tachi/projects/<sanitized-repo-name>/tachi-memory.db` only as a symlink alias.
If `tachi status`, `runtime_info`, or daemon startup reports
“Plan C split-brain”, the alias is a stale regular SQLite file. Repair it
explicitly:

```bash
tachi repair --rule R11 --dry-run --db <label-from-status>
tachi repair --rule R11 --apply --db <label-from-status>
```

The repair backs up the regular alias DB, copies alias-only memory ids into the
repo-local DB without overwriting existing canonical ids, rebuilds FTS, then
replaces the alias file with a symlink to `.tachi/tachi-memory.db`.

### Database Safety Rules

| Rule | Why |
|------|-----|
| **Single instance per DB** | The server acquires an exclusive file lock (`tachi-memory.db.lock`) at startup. Only one Tachi process should write to a given database file. |
| **No cloud-synced paths** | iCloud, Dropbox, OneDrive, and Google Drive are **incompatible** with SQLite WAL. Use a local-only directory (e.g., `~/.tachi/`). |
| **No concurrent CLI writes** | Do not run `sqlite3` INSERT/UPDATE on the database while the server is running. Read-only queries are safe with `PRAGMA busy_timeout = 5000`. |
| **Auto-recovery on startup** | The server runs `PRAGMA quick_check` on startup and auto-backfills an empty FTS index from the main `memories` table. |
| **Graceful shutdown** | The server handles SIGINT/SIGTERM to flush WAL and run `PRAGMA optimize` before exit. Avoid `kill -9`. |

Live SQLite databases should stay local. Sync encrypted bundles, append-only event logs, vault ciphertext, workflow summaries, wiki/skill artifacts, and performance aggregates instead.

---

## Legacy OpenClaw Integration

The legacy OpenClaw plugin and its dedicated build/package jobs have been removed. Before upgrading a source checkout used as an installed extension, disable its Tachi plugin and memory-provider selection in OpenClaw. Existing installed copies, generated JavaScript, memory databases, todo files and audit/usage logs are not removed or migrated automatically.

Use a supported native HTTP client configured in Step 2. Reworking OpenClaw around the public facade API is separate work; no replacement plugin is supplied here.

### MCP service DB scope

Start one resident daemon explicitly, for example:

```bash
tachi --daemon --port 6919 --no-project-db serve
```

`--no-project-db` makes the daemon global-only at startup and avoids inferring a project from its launch directory. Coding clients declare their calling workspace or registered project in HTTP headers; project routing and write isolation then apply per session. Database paths belong to the daemon configuration, never a generated public client entry.

---

## Available MCP Tools

Ordinary Agent and Worker (`delegate`) sessions expose the four coordination facades
`tachi_memory`, `tachi_task`, `tachi_staff`, and `tachi_a2a`, plus read-only `vault_connections`.
Ordinary agents need no profile setting. Workers cannot launch other workers.
The former GitHub control facade was removed; GitHub is a read-only source.
The remaining inventory in this section documents internal handlers retained
for server workflows and supported owner CLI commands. They are absent from
ordinary discovery and direct calls. A compact public catalog does not imply
that these internal implementations were physically deleted.

### Core Memory

Legacy direct memory aliases were retired; there is no backcompat catalog entry.
`list_memories`, `archive_memory`, and `memory_stats` remain live native routes,
while daily agent profiles should use `tachi_memory(action="get")` instead. The canonical
owners for permanent deletion and garbage collection are now the operator CLI:

```bash
tachi gc candidates --db /path/to/tachi-memory.db --prefix /kanban/ --out candidates.json
tachi delete plan --db /path/to/tachi-memory.db --id <memory-id> --out delete-plan.json
tachi delete apply --plan delete-plan.json --yes
tachi gc plan --db /path/to/tachi-memory.db --out gc-plan.json
tachi gc apply --plan gc-plan.json --yes
```

Both workflows are irreversible: their durable receipts are audit and
reconciliation evidence, not backups, and there is no restore verb. They are
operator-only; the model-facing Memory facade has no delete or garbage-collection
action.

`gc candidates` is read-only discovery. It reports exact IDs, full row hashes,
eligibility reasons and protecting reference identities without memory bodies.
The prefix is literal (`%` and `_` are ordinary characters), and the report is
never accepted as an apply plan. Other memory types remain `manual_review` or
`protected`; their namespace does not establish that they are garbage.

Automatic Kanban GC requires an explicit terminal state, a recorded terminal
transition time older than 30 days, an unprotected retention policy and no
protecting references. Active work, pinned/permanent rows and historical closes
without a known terminal time stay. A repeated terminal delivery preserves the
recorded time; reopening removes it. GC uses the same selector in the background
sweep and operator plan/apply, with the final check and deletion in one write
transaction. Plans made under the older GC policy are refused; generate a new
plan under the current policy.

The existing dispatch transition producer records `terminal_at` when it observes
an active task entering a terminal state. Legacy generic `category=kanban` rows
with `status=resolved` or `expired` but no observed terminal timestamp remain
protected; creation time is never substituted. This change adds no generic
close API and never automatically unpins a card.

The report lists its reference coverage: full nested metadata, supersession and
graph links, continuity event payload/provenance, and known state, dispatch,
adjudication and job evidence in the selected physical store. Malformed JSON
blocks automatic deletion. Memory text bodies, external files and other stores
are outside that scan. Explicit exact-ID `delete` retains operator authority and
can still break references when deliberately selected; review those references
before creating its separate plan.

### Knowledge Graph & Domains

Direct graph primitives were retired/internalized
off the MCP surface in #757 — no live tool call reaches them anymore; the
tachi-server facade helper layer that used to wrap them was deleted outright
once #913 found zero remaining in-crate callers, so only the
`memcore::MemoryStore` boundary remains. Agents get graph behavior through
`tachi_memory` auto-linking and recall's graph-spreading-activation
channel — there is no standalone graph-traversal action.

The domain registry (`register_domain`, `get_domain`, `list_domains`,
`delete_domain`) was retired in #972 — domains are no longer a first-class
MCP concept; there is no replacement action.

### State & Config

Raw KV state primitives were retired/internalized off the MCP
surface in #757 for the same reason — there is no facade equivalent for raw
KV state.

`runtime_info` is retained for internal diagnostics and supported owner CLI requests; it is absent from ordinary MCP discovery.

### Extraction & Ingestion

Ordinary model-authored memory uses `tachi_memory(action="save")` and
`tachi_memory(action="extract_facts")`. File, URL,
corpus, bulk, snapshot, and event ingestion requires an admitted typed adapter
or operator path with bounded source identity, provenance, and a receipt; it is
not a model-facing Memory action and is not hidden inside `save`.

### Neural Foundry (Context Lifecycle & Evolution)

`recall_context`, `capture_session`, `compact_session_memory`

Session compaction belongs to the host harness. The former `compact_context` and
`compact_rollup` tools are retired; `compact_session_memory` still persists host-produced artifacts.
The stateless `section_build` formatter is also retired; hosts assemble their own prompt sections.

### Capability Hub

Hub retains only `skill` and `plugin` capabilities, managed through supported
`tachi hub` commands. The upstream MCP proxy, connection pool and OAuth login
are retired; configure third-party MCP servers directly in the host. Historical
Hub database rows and migrations remain readable for on-disk compatibility.

`hub_quick_add` is retired; registration and explicit review remain separate
through `hub_register` and `hub_review`. Skill feedback and usage history remain,
while derived PageRank, merge hints, and rating/idle-driven hiding are retired.
Existing visibility, security scans, review decisions and historical metadata
are preserved; no skill is automatically re-enabled or unhidden. `wiki_lint`
checks Wiki data only; it no longer advertises or runs Skill-quality checks
or emits a `skill_quality` result.

Skill definitions remain available for review, versioning and export. Static
workflow documents must explicitly declare `"execution": "document"` and provide
string `content` (or `prompt` / `template`). Retained Skill document handlers
return that text verbatim; ordinary Agents load and follow Skills through
their host-native loader and tools. Arguments are
ignored, templates are not rendered, and the read still updates usage statistics.
Tachi-owned Prompt Skill execution is retired. Existing custom definitions are
retained for management and export, but implicit, LLM and mock execution modes
are not callable and are not automatically converted.

### Skill Packs

`pack_register`, `pack_list`, `pack_get`, `pack_project`, `pack_remove`, `projection_list`

### Retired Virtual Capabilities

Virtual-capability registration/binding/resolution/listing and hub-disconnect routes are retired;
there is no Hub MCP proxy or virtual routing replacement.

### Ghost Whispers (Pub/Sub)

`ghost_publish`, `ghost_subscribe`, `ghost_topics`, `ghost_ack`, `ghost_reflect`, `ghost_promote`

*(Aliases: `ghost_whisper`, `ghost_listen`, `ghost_channels`)*

### Handoff

The standalone handoff and orchestrator handoff routes have been removed (including issue promotion). Sessions use `tachi_a2a(action='respond')` or `tachi_task(action='handoff')`.

### Retired Kanban (Inter-Agent)

The legacy inter-agent card-posting, inbox-checking, and card-update tools are retired.

### Vault (Encrypted Secrets and Saved Connections)

Owner CLI commands manage encrypted credentials, pools and health. Agents use
`vault_connections` with `list`, `describe`, or `prepare` to discover scoped API
and SSH connection metadata; the MCP response never contains a secret value.
See [Vault connections](engineering/architecture/vault-connections.md) for
registration examples and authorization boundaries.

```sh
tachi vault init
tachi vault set EXA_API_KEY
tachi vault connection put --file exa-search.json
tachi vault connection run exa-search --keychain -- python search.py
# With a matching daemon already running for this global DB:
tachi vault unlock
# Configure the existing pool without resubmitting credential values:
tachi vault setup-rotation MY_API_KEY --total-keys 2 --strategy round_robin
```

The raw Vault MCP management tools are physically retired, including from
the internal registered catalog. The OpenClaw raw Vault passthroughs are also retired. Owner session
commands use the same local daemon through a fixed authenticated endpoint;
restart an older daemon if the CLI reports unsupported owner management.
An error from a matched daemon is not downgraded to local or raw MCP execution.
`setup-rotation` requires a matching unlocked daemon. Without one it refuses
before opening a local database; `set-pool` retains its existing offline flow.

#### Project env CLI (`tachi env`)

Store explicit project bindings in `.tachi/vault.env`:

```dotenv
LONGPORT_APP_SECRET=vault:longbridge.1.secret
GOOGLE_API_KEY=vault:google.1.api_key
```

```sh
# Inspect bindings without decrypting values
tachi env plan
# Inject only declared bindings into a child command
tachi env --keychain run -- cargo test
# Explicit stdout export for a shell/direnv workflow
eval "$(tachi env --keychain export)"
```

`env run` and API connection run share one resolver. The declared values override
the same-named child variables; missing, denied, invalid or empty secrets stop
the launch before spawn. Other parent variables remain inherited. Child exit
codes propagate to the CLI caller. Export prints plaintext by explicit request;
keep it out of logs and tracked files.

The binding file is looked up from the working directory up to the enclosing
checkout root, the nearest directory that holds a `.git`; a nested checkout never
inherits the bindings of the project around it. It is read without following a
symlink out of that directory. Names that choose what the child loads or executes
(`PATH`, `LD_*`, `DYLD_*`, `NODE_OPTIONS`, `GIT_SSH_COMMAND`, ...) are reported as
ignored lines and never injected.

The bare global `tachi env`, `tachi env sync`, and implicit `tachi vault exec`
entrypoints are retired. There is no generated-env-file writer. Keep only Vault
references in version control. Existing `.tachi/env.generated` files are not
erased automatically; remove obsolete plaintext files after migrating callers.
The existing doctor warning for tracked generated files remains useful.

Project dispatch retains its existing provider/runtime integration and binding
behavior. For credential profiles, new writes use `env`, `config_content_env`,
or a temporary file `config_overlay` inside a caller-granted run directory;
`file_copy` and persistent `config_patch` are retired. Historical managed-file
cleanup remains available. See [credential adapters and cleanup](engineering/architecture/credential-adapters-cleanup.md).

#### DLQ and dispatch safety

- **`dlq_list`**: retains failure records for diagnosis. Generic `dlq_retry` replay is retired. Hosts inspect the failure and action-effect recovery guidance before issuing an explicit tool call; typed background-job recovery is unchanged.
- **Bare dispatch dedupe**: repeated identical `tachi_staff(action='start')` requests without a `flow_id` coalesce via fingerprint locks under `~/.tachi/runs/.dispatch-dedupe/`.
- **Crash recovery**: restarting the daemon reconciles orphaned dispatch runs left by abrupt process exit.

See also: [`docs/engineering/architecture/safety-hardening-2026-06.md`](engineering/architecture/safety-hardening-2026-06.md).

### Sandbox & Governance

`tachi_sandbox` remains an internal governance handler. It is not available to ordinary Agent MCP clients, and selecting an admin profile does not expose it. Use only supported owner management commands for changes.
The legacy standalone sandbox policy/rule/audit names are retired and no longer routed in v2.0.0.

### Retired Recommendations

The public recommendation routes, capability-bundle assembly, and generative skill-evolution APIs are retired and deleted by #1690 C3; the router rejects them as unknown tools. Surviving internal dispatch-profile recommendation consumes the DecisionFactLedger and abstains when there is no evidence.

### Facade & Delegation

Agent and Worker discovery contains `tachi_memory`, `tachi_task`, `tachi_staff`, `tachi_a2a`, and read-only `vault_connections`.

*Standalone web search is retired. Retained handlers such as `tachi_verify`
are not additional public MCP tiers.*

Standalone unstick, wiki-organization, and skill-chaining routes are retired.
Use the host for debugging decisions, repository file organization and Skill
execution. `tachi_agents` retains `list` and `profiles`; heuristic `select` is
retired. Retained Skill handlers only read explicitly declared document Skills;
legacy prompt/model execution definitions are not executed. These internal
handlers do not add tools to the ordinary Agent catalog.

### Wiki System

Retained internal handlers: `wiki_lint` and `tachi_wiki`. The Wiki facade exposes
`write`, `search`, `browse`, and `read` actions. Use supported Wiki owner CLI
commands for management and the ordinary Memory facade for retrieval.

### Utilities

`sync_memories`, `tachi_init_project_db`, `tachi_audit_log`, `dlq_list`, `get_pipeline_status`

Use the host tool inventory or MCP `tools/list` for discovery; the `tachi_tools`
alias is retired. The fixture-driven `tachi_component` registry, startup seeding,
and briefing/status sections are retired. Existing `/components/v0/` rows and
typed relations remain readable; executable dependency and security checks remain.

The `tachi_domain_adapter` lorebook importer (including `worldbook_import`) is
retired. Applications own their input conversion and can submit neutral events
through `tachi_event`. Existing `world_book` events, projections, IDs and context
reads remain unchanged.

Default `tachi doctor` is the canonical read-only diagnostic owner. It does not
write the manifest, database, sidecars, cache, or daily markers; `--fix` and
`--run-daily` are explicit mutation intents. Doctor scans are not exposed as a
model-facing Memory action.

---

## Agent MCP Entry and Compatibility

Ordinary setup has one default Agent entry. Start the daemon, then generate the
host's native HTTP configuration without a profile selector:

```bash
tachi --daemon --port 6919 serve
python3 scripts/setup_agent_mcp.py --agent claude-code --url http://127.0.0.1:6919/mcp
```

The five default tools are `tachi_memory`, `tachi_task`,
`tachi_staff`, `tachi_a2a`, and read-only `vault_connections`. The old `standard`
spelling remains compatible. Existing `observe` and `coordinate` settings (plus
the retired memory-only profile and legacy `agent` alias) retain their action
restrictions. Worker contracts keep `delegate` and continue to deny recursive staffing.

`operate`/`ops`, `admin`/`emergency`, and their privileged aliases are retired
and rejected in CLI/environment profile settings and HTTP metadata. Use
supported owner CLI commands for maintenance. The daemon validates their
private capability and the specific requested tool without publishing a
larger Agent catalog. Neither the private capability nor its authorization
header belongs in a generated host or Worker configuration.

New Homebrew services use the default without setting `TACHI_PROFILE`. The
shell installer preserves an explicitly supplied legacy restriction; the
daemon validates it at startup. No existing client files are rewritten until
you apply a configuration update.

First-party Tachi MCP is HTTP-only. Bare `tachi` and `tachi serve` refuse before
startup; `TACHI_DISABLE_STDIO_PROXY=1` does not restore the retired transport.
Replace command/args client entries with native HTTP configuration.

---

## Troubleshooting

| Problem | Solution |
|---|---|
| `tachi: command not found` | Run `brew tap kckylechen1/tachi && brew install tachi`, then verify PATH |
| MCP tools not appearing | Check your agent's MCP config file path and JSON syntax |
| `tachi_memory(action="save")` fails | Ensure `VOYAGE_API_KEY` is set (required for embedding) |
| Search returns no results | Memory store is empty — save some memories first |
| Database locked errors | Only one Tachi instance should access each database file |
| A tool is absent from `tools/list` | Use the visible facade for ordinary work or a supported owner CLI command for maintenance. Switching to Ops/admin is retired and cannot grant access. |
| Tests prompt for a Vault password under tmux or an interactive terminal | Run tests with `TACHI_TEST_FORCE_NO_TTY=1`, for example `TACHI_TEST_FORCE_NO_TTY=1 cargo nextest run --workspace --locked --profile ci`. Test builds use this override to force the no-TTY path; redirecting stdin alone does not prevent `rpassword` from opening `/dev/tty`. |

---

## Uninstall

```bash
brew uninstall tachi && brew untap kckylechen1/tachi
```

To also remove data:

```bash
rm -rf ~/.tachi
```
