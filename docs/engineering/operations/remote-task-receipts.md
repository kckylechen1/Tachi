# Remote task admission, execution and receipts

An origin submits a bounded `review_revision`, `verify_pr` or `workspace_agent` job through the
[mutual-TLS gateway](remote-admission.md). The destination's operator selects
how it handles eligible jobs. The origin uses authenticated receipts to track
admission, worker start, terminal outcome and cleanup.

## Configure the destination

The gateway keeps its existing explicit identity, certificate, private key, CA
and private home configuration. To expose the remote profile, add a public HTTPS
origin and repository/job grants to each enrolled peer that may submit or read
tasks:

```json
{
  "public_endpoint": "https://mac-gateway.example",
  "peers": [{
    "agent_identity_id": "agent-cloud",
    "host_id": "cloud-host",
    "public_key_sha256": "<enrolled DER SPKI SHA-256>",
    "repositories": [{
      "repository": "owner/repository",
      "jobs": ["review_revision", "verify_pr"]
    }]
  }]
}
```

This fragment extends the complete gateway configuration; it is not a standalone
file. Missing `repositories` means no Git job grant. A repository identifier
is an exact, case-sensitive `owner/name`, not a clone URL or filesystem path.
These peer grants control access to requests and receipts. For local admission,
the gateway also checks its own repository and job policy. Select the top-level
`execution_mode` in the protected destination configuration.

| `execution_mode` | Effect on an eligible new request |
| --- | --- |
| `refusal_only` (default) | Returns a durable `execution_unavailable` refusal. No local claim, run or worker is created. |
| `admit_only` | Checks the destination policy, Git or enrollment revision and resource slot. Success creates a local WorkClaim and run, and returns `TASK_STATE_SUBMITTED`. No worker starts. |
| `execute` | Performs the same admission checks, then supervises the native reviewer, installed PR verifier or workspace agent. Its receipts distinguish start, cancellation request, terminal result and cleanup. |

For Git jobs in either admission mode, configure `destinations` with the local
repository-to-project mapping, allowed jobs, adapter policy, slot, concurrency
limit and lease. For `verify_pr`, the requested commit must match the local
`refs/pull/<N>/head`. In `execute` mode, supply a protected, disjoint
`worker_runs_dir` and, for `verify_pr`, the operator's `verify_command`.
The peer supplies neither the worker command nor the checkout path.

Configuration is a process-start snapshot. To change enrollment, repository
grants, host identity or the trust domain, update the protected operator file and
restart the gateway. Removing a grant hides historical tasks from that peer as
well as refusing new submissions and replays. Key revocation remains the existing
live, durable `a2a remote revoke` operation and does not wait for restart.

The store is Product schema **49**. Portable remains **44**. An older Product
store must cross the normal explicit migration gate. Use
`tachi --allow-schema-migration a2a remote serve --config /absolute/gateway.json`
only for the operator-selected store after normal backup/deployment preparation.
Ordinary startup still denies implicit migrations. V45 extended the existing
A2A envelope/receipt pair. V46 added `a2a_remote_submissions` for origin intent,
v47 added durable destination runs, v48 added bounded review results and v49 added workspace targets and results.
The origin table does not claim a destination admission or receipt before a
verified response exists. Existing local/inbound rows and constraints remain.

## Enroll a workspace and run a v2 task

Use [paired gateway identities](remote-admission.md#pair-over-tailscale).
A workspace can be a plain directory or a Git checkout. The operator chooses
the root and bumps `enrollment_revision` when changing the enrollment.
For example, add this top-level destination policy and select `execute`.

```json
{
  "workspaces": [{
    "workspace_id": "ncsexper",
    "enrollment_revision": 7,
    "canonical_project": "ncsexper",
    "root": "/absolute/ncsexper-work",
    "workspace_kind": "directory",
    "allowed_operations": ["inspect", "prepare_edit", "apply_edit"],
    "adapter_profile": "codex_terra_write",
    "write_policy": {
      "allowed_files": ["FSW_PSW.MAN"],
      "allow_create": false,
      "allow_delete": false,
      "max_file_bytes": 1048576
    },
    "resource_slot": "ncs",
    "max_concurrent_runs": 1,
    "lease_ttl_secs": 600
  }]
}
```

Grant the origin peer `workspaces` entries containing `workspace_id` and
`operations`. Give the destination peer in the origin config matching
`outbound_workspaces` entries with the revision and origin WorkClaim's
`canonical_project`. Set that claim's expected head to
`workspace:ncsexper@rev:7`. The request uses the same sender, recipient,
trust domain, distinct nonce and idempotency key, timestamps and origin claim
as v1. Replace the Git fields with the following job fields.

```json
{
  "kind": "tachi.remote_job/v2",
  "job": "workspace_agent",
  "workspace_id": "ncsexper",
  "enrollment_revision": 7,
  "workspace_operation": "prepare_edit",
  "target_paths": ["FSW_PSW.MAN"],
  "prompt": "Compare the trace and prepare the requested manual change."
}
```

The request can also include static `context` and a lowercase SHA-256
`baseline_digest`. A mismatch returns `workspace_conflict` before launch.
Workers receive a plain snapshot with the top-level `.git` omitted. Use
ordinary, single-link files only. The walk allows 4,096 entries and 64 MiB
of file contents. macOS Seatbelt and Linux bubblewrap deny or mask the live
roots. Windows uses restricted tokens and per-run NTFS grants.

| Operation | Effect and terminal receipt |
| --- | --- |
| `inspect` | Read-only snapshot, even with a writable profile. Any file change fails. The apply state stays null. |
| `prepare_edit` | Returns a staged summary and sorted changes. The live tree stays unchanged. Success reports `prepared`. |
| `apply_edit` | Runs a new edit with a writable claim. The `staged_apply` policy checks the live baseline again and reports `applied` with a whole-tree digest, or `conflict` on drift. |

Both edits require a writable native profile. Each changed path must be in
`allowed_files` and, when supplied, `target_paths`. Creation and deletion
require separate opt-ins. Compute the baseline and post-apply digest by sorting
relative POSIX paths by UTF-8 bytes. For each file concatenate the path byte
length (u64 big-endian), path bytes, content length (u64 big-endian) and raw
32-byte SHA-256 of the contents. Hash the concatenated records with SHA-256
and encode as lowercase hex.

After worker reaping and credential cleanup the supervisor syncs backups,
per-entry publication markers, and `apply-journal/journal.json` before entering
`applying`. Each replacement is an atomic sibling rename that preserves the
existing Unix file permissions (`mode & 0777`) on both forward apply and
rollback. Multi-file changes may be briefly visible during publication. On
failure or restart the gateway restores published entries from backups and
removes newly created files before releasing the claim; if a concurrent local
edit lands on a target before that entry is published, published predecessors
roll back cleanly and the run finishes as `conflict` without holding the claim.
If a backup is missing or an already-published target now has a third version,
preserve the whole run directory and resolve the conflict before restarting.
The gateway holds the claim and refuses unsafe recovery.

Negotiate both v2 extension URIs (`urn:tachi:a2a:ext:delegation:v2` and
`urn:tachi:a2a:ext:provenance-receipt:v2`) alongside v1. The
`tachi.remote_receipt.v2` provenance includes the enrollment and operation.
Non-terminal edits report `pending` throughout internal staging so the same
revision always reconciles identically. Use `status --reconcile` for
`workspace_output` with at most 64 KiB of text, its result digest,
`changed_files` and optional `post_apply_digest`.

After a lost acknowledgement, v2 uses one authorized `GetTask` by
`idempotencyKey` (O(1) RPCs). Offline `cancel` records local intent and
disables resending. An unsent request becomes blocked with
`canceled_before_send`. For a possibly delivered job, reconnect and run
`status --reconcile` to forward the request. Only a terminal destination
receipt confirms cancellation. An apply already in progress may finish.

## Configure and submit from the origin

The origin uses its protected gateway configuration and explicitly enrolled
destination. Inbound `repositories` grants never authorize outbound work. Add
the separate outbound grant and the existing local project's exact canonical
name (the project recorded on its WorkClaim):

```json
{
  "origin_database": "/absolute/origin-home/global/tachi-memory.db",
  "peers": [{
    "agent_identity_id": "agent-mac",
    "host_id": "mac-host",
    "public_key_sha256": "<enrolled DER SPKI SHA-256>",
    "endpoint": "https://mac-gateway.example",
    "outbound": [{
      "repository": "owner/repository",
      "canonical_project": "<actual local WorkClaim project>",
      "jobs": ["review_revision"]
    }]
  }]
}
```

This is another fragment of the complete configuration. `origin_database`, when
present, must name an existing regular file under the protected `home`, owned by
the operator account and not writable by other users. It allows the origin to
reuse the normal daemon's global WorkClaims and store its submissions in the
same transaction. Without it, origin commands use `home/global.db`. Do not copy
claims into a second ledger. The gateway's Serve/Revoke authority remains in
`home/global.db`; the origin checks key retirement in **both** stores, before
reserving an attempt and again after TLS health, immediately before POST. An
unreadable authority ledger prevents sending. Both existing stores must pass the
explicit migration gate; neither command starts background workers.

Prepare a private, operator-owned `0600` JSON file containing exactly the
business object described below. Use an actual current local WorkClaim and its
current transition version, exact repository/head, and explicit key/nonce.
Select and redact any review snapshot before freezing this file. There is no
automatic memory export, reference expansion, command selection or key renewal.

```sh
tachi a2a remote submit --config /absolute/origin.json \
  --request /absolute/selected-job.json --prepare-only
tachi a2a remote resume --config /absolute/origin.json \
  --submission remote-submit-EXACT-ID
tachi a2a remote status --config /absolute/origin.json \
  --submission remote-submit-EXACT-ID
```

Plain `status` reads the local submission snapshot. Adding `--reconcile`
refreshes it from the enrolled destination without sending the job again.

```sh
tachi a2a remote status --config /absolute/origin.json \
  --submission remote-submit-EXACT-ID --reconcile
```

With a known task ID, the origin calls `GetTask` directly. For Git v1, if a send attempt
left the submission `unknown` without an ID, the same command first searches
authorized `ListTasks` pages for the frozen input digest. Discovery requests
no artifacts and stops after 5,000 tasks or 15 seconds. Only a validated
`GetTask` receipt for the identified task can advance the local snapshot.
If the task is absent, the lookup is interrupted or the receipts disagree,
the command fails and the submission stays unresolved. Older tasks may fall
outside the search window. Keep the original submission ID for investigation.

Git v1 cancellation requires a known task ID. Use `tachi a2a remote cancel --config
/absolute/origin.json --submission remote-submit-EXACT-ID` and reconcile to
observe the outcome.

Omit `--prepare-only` to prepare and send in one command. Preparation checks the
actual local holder, active lease, transition version, project and expected
head, plus the operator's repository/job grant. It atomically freezes the body,
SHA-256, key, nonce, destination/host/key/endpoint and origin claim reference.
The entire framed RPC is bounded to 32 KiB. Same-key identical preparation
returns the existing submission; changed bytes or destination binding conflict.

Every attempt is committed before network I/O. The client checks the destination
certificate chain, hostname and enrolled SPKI before HTTP, then checks the
authenticated health identity/domain. It reloads operator policy and rechecks
both current key retirement and the local WorkClaim immediately before the task
POST. Revocation or claim transitions after that authorization point cannot
recall bytes already sent. Destination execution and cancellation remain a
separate admission/lifecycle seam. Redirects, ambient proxies and implicit HTTP
retries are disabled.

Each host judges the other's timestamps with its own clock, so both sides
tolerate the other clock running ahead by up to 60 seconds
(`REMOTE_CLOCK_SKEW_TOLERANCE_SECS`, one constant shared by origin and
destination). The destination admits a first submission whose `issued_at` is at
most that far ahead; the origin accepts refusal receipts stamped at most that
far ahead. Expiry is never relaxed: a first submission whose `expires_at` has
passed on the destination's clock is refused, and the 15-minute TTL bound is
unchanged. Timestamps a host writes for its own rows use the canonical
millisecond UTC form.

Automatic submission is bounded to three attempts across all CLI invocations,
inside the original start window. A 45-second durable reservation covers the
health and POST deadlines (15 seconds each); concurrent/early resumes return the
existing state. After a crashed sender's reservation expires, resume consumes
the next attempt with exactly the original bytes. Late responses are fenced by
the attempt token. No database write lock is held during network I/O.

| Origin state | Meaning |
| --- | --- |
| `pending` | Frozen; no attempt reserved. Current policy and authority still need to pass. |
| `in_flight` | An attempt was durably reserved. The destination result is not known yet; a crashed process can leave this until recovery. |
| `refused` | A validated destination receipt names the reason, such as `execution_unavailable`, `head_not_found`, `policy_denied`, `resource_exhausted` or `claim_conflict`. |
| `submitted` / `working` | The destination admitted the job / recorded a worker start. These states can also carry a later `cancel_requested` receipt. |
| `completed` / `failed` / `canceled` | The destination recorded a terminal outcome. Read the separate `cleanup` receipt for the cleanup result. |
| `blocked` | No attempt was made; the start window, claim or frozen destination binding prevented egress. |
| `unknown` | At least one attempt was reserved, but no valid destination outcome is established. Includes lost replies, invalid receipts and exhausted retries. |

A store that cannot answer an authority recheck is not an authority verdict. The
attempt is then recorded as `unknown` with `destination_authority_unavailable`
or `origin_authority_unavailable` and stays retryable, because no task bytes
were sent. Only a revoked key or a changed claim, binding or attempt records a
`*_authority_changed` error and stops automatic retries.

Status contains headers, counters and validated receipts, never the frozen
question/context. `retry_allowed` records the remaining automatic-retry policy;
current claim, key, grant and time checks still apply. Missing enrollment/grants
or an already revoked gateway key fail the command before allocating another
attempt; a previously prepared row remains inspectable. A permanent HTTP/RPC
refusal stops retries but remains `unknown` unless the host's exact durable
refusal Task was validated. It is not proof that an earlier attempt created no
task. After exhaustion, run `status --reconcile` with the original submission
ID. Keep the same key, nonce and destination even if the lookup fails.

## Wire profile

The authenticated routes are `GET /.well-known/agent-card.json` and `POST /rpc`.
The gateway never mounts the local MCP router. AgentCard advertises the A2A 1.0
JSON-RPC binding, owner mTLS, both required extension URIs and the configured
destination mode's capabilities. Its JSON follows the normative
[A2A v1.0.0 protobuf model](https://github.com/a2aproject/A2A/blob/v1.0.0/specification/a2a.proto),
including `securityRequirements` and `mtlsSecurityScheme`.

Every RPC requires these headers:

```text
Content-Type: application/a2a+json
A2A-Version: 1.0
A2A-Extensions: urn:tachi:a2a:ext:delegation:v1,urn:tachi:a2a:ext:provenance-receipt:v1
```

`application/json` is also accepted. Compressed bodies, unknown extension URIs,
duplicate JSON keys and requests above 32 KiB are refused. Version/extension
negotiation happens before business processing. Errors do not echo rejected
business input. Request IDs are nonnegative safe integers or bounded opaque
tokens; notifications and batches are outside this profile.

`SendMessage` accepts one `ROLE_USER` message with one `{ "data": ... }` Part and
`configuration.returnImmediately: true`. It returns `{ "task": ... }` under the
JSON-RPC result. Task/context IDs are assigned by the destination; incoming task
continuations, metadata, text/file Parts and arbitrary job fields are refused.

The business object contains exactly:

| Field | Contract |
| --- | --- |
| `kind` | `tachi.remote_job/v1` |
| `sender`, `recipient`, `trust_domain` | Exact admitted peer and destination bindings; bounded identifiers |
| `idempotency_key`, `nonce` | Distinct opaque tokens of 1–128 bytes |
| `issued_at`, `expires_at` | UTC `Z` timestamps, a positive start window no longer than 15 minutes; `issued_at` may be up to 60 seconds ahead of the destination's own clock |
| `repository` | Exact repository in this peer's configured grant |
| `head_sha` | A 40- or 64-character lowercase commit ID; recorded as input, not asserted fetched |
| `origin_claim` | `{ "claim_id": "...", "transition_version": 0 }`; revision is an integer at most 2^53−1 |
| `job` | `review_revision` or `verify_pr`, also present in the repository grant |
| `pull_request` | A positive 32-bit integer, required only for `verify_pr` |
| `question` | Optional UTF-8 text up to 4 KiB, only for `review_revision` |
| `context` | Optional closed static snapshot below, only for `review_revision` |

Optional fields must be omitted when unused; explicit null values are refused.
`verify_pr` rejects `question` and `context` even if empty. A context contains only
`source_ref`, `source_revision`, `text`, and `sha256` of the UTF-8 text, and its
serialized size is at most 16 KiB. References are bounded opaque tokens. The
gateway never fetches them or writes their contents into memory/recall stores.
Known credential patterns and hidden-reasoning delimiters are rejected. This
screening complements explicit operator selection/redaction and the origin's
current-claim egress gate; it does not automatically select or export memory.

The immutable digest covers every admitted business field, including the nonce,
start window and optional context. It excludes the JSON-RPC/message IDs and the
transport connection. The closed schema uses fixed ASCII keys, Unicode strings
and nonnegative safe integers; recursively sorted JSON therefore matches RFC
8785 on this restricted domain. The implementation does not expose a general JCS
canonicalizer or accept floating-point authority fields.

## Persistence and reconciliation

The remote namespace is distinct from local mailbox project digests. A sender's
`idempotency_key` identifies one durable remote task across repositories. An exact
replay returns that same task and its current receipts; changed business bytes
conflict. A nonce cannot be moved to a different key within a sender/domain.
Admission, recipient binding, current repository/job grant and replay writes are
checked in the same existing SQLite transaction. Expired first submissions are
refused; an already recorded task remains readable and replayable after its start
window, subject to current authority.

One issuer may hold at most 5,000 tasks whose body is still retained. A further
first submission is refused with `-32006 Peer task quota exceeded` until
retention scrubs bodies; another issuer, and an exact replay, are unaffected.

The destination records the envelope and its first two receipts atomically.
A durable refusal has `received` and `authorization_refused` receipts,
`TASK_STATE_REJECTED` and no local claim/run IDs. Successful admission has
`received` and `admitted` receipts and binds a local claim and run. In both
cases the snapshot includes the input digest, origin/destination, repository and
head, origin claim revision, gateway admission reference and monotonic revision.

`GetTask` returns the current bounded receipt snapshot with `historyLength: 0`.
`ListTasks` accepts `pageSize` (1–100, default 20), `pageToken`,
`historyLength: 0` and `includeArtifacts: false`. Other filters are outside this
first profile. It filters ownership/domain/destination/host/grants before returning
tasks, totals or a cursor. The opaque cursor is an already authorized task ID;
knowing or editing a cursor grants no authority, and reconnecting as the same
principal can resume a page.

Another enrolled peer cannot get, cancel or subscribe to a task by ID. Missing
and unauthorized IDs have the same `TaskNotFoundError`. On an active task,
`CancelTask` records `cancel_requested` and signals the supervisor when one
exists. A refused or terminal task returns `TaskNotCancelableError`.
`SubscribeToTask` reports unsupported streaming. Use `GetTask` to read the
latest authorized receipts.

Bodies use the existing maintenance class: terminal content is scrubbed after
90 days, while immutable header/digest/receipt tombstones remain for replay.
Origin bodies use the same maintenance workflow and 90-day policy: every body
becomes eligible 90 days after original expiry; refused or blocked bodies are
also eligible 90 days after their state update, whichever condition is met first.
A batch scrubs at most 100 origin bodies, preserving immutable replay
headers and any receipt. The new maintenance class advances canonical GC plans
to policy `tachi-memory-maintenance-v3`; regenerate an older plan before apply.
After a successful `review_revision`, run `tachi a2a remote status --config <file>
--submission <id> --reconcile` to read the UTF-8 final answer in `review_output`.
The destination retains up to 64 KiB with the task body, including after worker
cleanup and gateway restart. Oversize or sensitive output fails the task with
`review_output_too_large` or `review_output_withheld`. Previously completed
tasks and tasks past retention still return their receipts.

The origin requests this optional GetTask projection with
`Tachi-Include-Review-Output: 1`. It checks the text artifact against the
completed receipt's SHA-256 before returning it to the operator. Receipt
history, ListTasks and offline status contain only the lifecycle snapshot.
The review is worker-authored content. It carries no verification authority.

Receipt JSON is authoritative only as an observation over the authenticated
gateway channel; an exported unsigned copy is not independent proof.

## Verification and remaining activation work

The existing dogfood runner exercises real TLS, protocol negotiation, closed
business input, concurrent first submission, cross-repository key collisions,
nonce reuse, a deliberately unread acknowledgment, reconnect/restart recovery,
cross-peer task/cursor access, grant removal and key revocation. It covers
refusal with no local run, admission with no worker, and supervised execution:

```sh
python3 scripts/dogfood_e2e.py --tachi /absolute/candidate --only remote-admission
```

The same scenario also obtains a real WorkClaim through normal daemon MCP,
submits through the product origin CLI, drops authenticated replies, kills and
restarts the sender across its durable reservation, checks the three-attempt
ceiling, rejects mismatched receipts and changed endpoints, and exercises live
claim release and gateway-key revocation across separate existing stores.
After three lost replies, the drill checks that an empty list, a missing
task or conflicting receipt history leaves the submission unknown. Once
replies resume, the origin recovers the original refusal and reads it
offline, with only three sends and one destination task throughout.
Its TLS-terminating fault proxy is test infrastructure; deployment still uses
the separately reviewed pass-through relay boundary.

Use the command above for a loopback recovery drill. In `admit_only`, the
fixture stops its temporary gateway after `CancelTask` records revision 3.
While disconnected, `status --reconcile` must fail at the health request and
plain `status` must still show revision 2. Restarting with the same home,
identity and port lets `status --reconcile` read revision 3 without another
submission. Check that the task, input digest, run and claim match the original
admission, with one attempt, one run, one active claim and zero dispatches.
`cancel_requested` leaves the task submitted. It does not confirm cancellation.

In `execute`, the fixture resends the completed PR 101 job directly to the
restarted gateway and checks for HTTP 200 with an identical receipt. After
PRs 102 and 103 finish, it checks that PR 101 still has one verifier launch
and one persisted run with the original task and run IDs.
The verifier and GitHub reference are fixtures. This drill covers neither
a live GitHub verdict nor recovery of a running worker on a remote host.

The [A6/A7 handoff](https://github.com/kckylechen1/Tachi/issues/2428)
retains the deployment checks: verify separate gateway/worker OS authority on
the named hosts, enroll the owner-operated TLS pass-through endpoints, and
exercise reconnect and key rotation/revocation. Run Cloud → Mac
`review_revision` and Mac → DGX2 `verify_pr` on those hosts. Check one worker
launch per accepted job, cancellation and cleanup. For DGX2 verify zero
agent-memory reads and a GitHub receipt for the exact PR head. GitHub remains
authoritative for acceptance.

## Project dispatch and detached file jobs

The operator or a local agent runs these scripts on the Mac. A Linux node
needs a trusted SSH alias, Python 3, Docker and approved local images. Use the
profile format below. For large files add `"gzip": "<image ID>"` and/or
`"hash-file": "<image ID>"` under `jobs`. The images must provide GNU
`/usr/bin/timeout` plus `/usr/bin/gzip` or `/usr/bin/sha256sum`, respectively.
The Docker host receives the file and manifest. Only send shareable inputs.

### Register a node and check availability

```sh
umask 077
registry="$HOME/.tachi-edge-nodes"
python3 scripts/tachi_edge_nodes.py register --registry "$registry" --node /absolute/node.json
python3 scripts/tachi_edge_nodes.py list --registry "$registry" --probe
```

Registration creates a private copy and refuses overwrites. Pass its returned
`path` to the controller. Without `--probe`, listing is offline. Probing reports
SSH reachability, architecture, CPU count, physical memory and which permitted
jobs have their pinned images installed. It does not run the images, test the
tools inside them or reserve resources. Choose a node explicitly. To revoke
future dispatch and resume through its registered path, run
`python3 scripts/tachi_edge_nodes.py disable --registry "$registry" --name pilot`.
This does not cancel running work or revoke independent profile copies.

### Borrow a verifier until a deadline

For a temporary node, start with the verifier profile below. Change `schema`
to `tachi.edge.node.v2` and add one required field, for example
`"expires_at": "2027-03-04T12:00:00Z"`. Choose your own deadline in UTC,
to the second, allowing time to retrieve and acknowledge the result.
The original `tachi.edge.node.v1` profile keeps its exact fields and has
no automatic expiry. Both versions use the same fixed verifier jobs.

At or after the deadline on the controller clock, registration fails.
The registered copy remains visible and can still be disabled. Only v2
list entries include `expired`. An expired profile keeps its stored
`enabled` value and shows `online: null` even with `--probe`. No SSH
probe starts for that entry.

Expiry applies to the selected local profile, independently of the Hub
claim lease. The controller checks it when preparing, claiming, submitting,
resuming, renewing, fetching, completing and acknowledging a job. An action
already started may finish, including release after successful completion.
Expiry cannot cancel a running container or revoke a separate profile.

If a check fails, preserve the original state. An expired profile blocks
`--resume` even for a parked job. As with a disabled profile, `--reconcile`
exits 2 with `local=unverified` and `next_step=manual_reconciliation`.
A claim may remain open or an output may still await ACK. To resume, the
operator needs a current grant matching the original node, host, template
and image, plus the usual recovery checks below. A declaration or advisory
message cannot renew the grant. Never resubmit just because it expired.

### Dispatch from a real checkout

Use the existing local Hub's loopback URL, the actual Git root and a regular
file under that root. The example assumes a registered node named `pilot`,
a running Hub on port 3000 and an approved input. Replace those values before
running. Use a fresh private state path outside the checkout.

```sh
project=/absolute/path/to/checkout
hub=http://127.0.0.1:3000/mcp
work=$(mktemp -d "$HOME/edge-job.XXXXXXXX")
python3 scripts/tachi_edge.py --project-root "$project" --hub "$hub" \
  --node "$registry/pilot.json" --state "$work/state" \
  --job gzip --input "$project/artifact.bin" --park
python3 scripts/tachi_edge.py --project-root "$project" --hub "$hub" \
  --node "$registry/pilot.json" --state "$work/state" --resume
```

Omit `--park` to wait in one invocation. The controller uses the local identity
`edge-<node>`, checks the project and database paths, claims the input path as
a read-only verifier and checks the actual Git HEAD and input digest. It explicitly targets
the bound project for evaluation, even with an eval domain route, and checks the returned read target before
releasing the claim. No mailbox is consumed. The operator's Hub stays running.
Keep the node profile enabled, the original checkout and file unchanged, and
use the same Hub and state directory when recovering. A private drill state
cannot be converted into a project evaluation.

### Compare an intended project job across agents

Before either agent submits work, the first agent can record the intended
input and revision. The second agent selects its own local checkout, profile,
Hub and input, then compares them offline. After a run, the agent holding the
state can check the same declaration against the journal and any result.

```sh
python3 scripts/tachi_edge.py --project-root "$project" --hub "$hub" \
  --node "$registry/pilot.json" --prepare --job gzip --input "$project/artifact.bin" \
  > "$work/expected.json"
python3 scripts/tachi_edge.py --project-root "$project" --hub "$hub" \
  --node "$registry/pilot.json" --prepare --job gzip --input "$project/artifact.bin" \
  --expect "$work/expected.json"
# Once the separately authorized job has stopped, use its original state.
python3 scripts/tachi_edge.py --project-root "$project" --hub "$hub" \
  --node "$registry/pilot.json" --state "$work/state" --reconcile \
  --expect "$work/expected.json"
```

`--prepare` emits one `tachi.edge.declaration.v1` JSON line (at most 4096
bytes) containing the job template, node name, image ID, Git HEAD, relative
input path, SHA-256 and byte count. Share it only where these facts may be
disclosed. It omits the input bytes, SSH alias, Hub, absolute paths, claim
and job IDs. The controller checks the local profile and project input.
It validates the Hub URL without contacting it or creating state.

`--expect` compares all fields with the supplied local UTF-8 JSON file.
Preparation returns the same declaration on a match. Reconciliation adds
`expectation=matched` and retains its usual result and next step, including
a rejection or manual inspection. A mismatch exits 2. Reconciliation then
reports `local=unverified`. Neither command submits work or reads execution
parameters from the file. The comparison does not pin a future submission,
authenticate a project or sender, or establish that a particular run occurred.
Only use `--expect` with these two offline project commands.

### Require a match when submitting a new project job

An input or checkout can change after an offline comparison. If you have
authority to start a new job, add `--require-declaration FILE` to that
submission. Choose the project, Hub, node profile, job and input locally.
Use a fresh state path. The following command starts work on a match.

```sh
python3 scripts/tachi_edge.py --project-root "$project" --hub "$hub" \
  --node "$registry/pilot.json" --state "$work/checked" \
  --job gzip --input "$project/artifact.bin" \
  --require-declaration "$work/expected.json" --park
```

The controller reads the declaration once. An invalid file or an initial
mismatch exits 2 before state creation or Hub contact. The controller checks
the local snapshot, source, checkout and enabled grant before contacting the
Hub and again before claiming work. The manifest must match the facts already
checked. The file supplies no execution parameters or authority. Independently
verify the project, Hub and SSH destination. The declaration omits all three.

These checks cannot make local files and a Hub claim change atomically. A late
failure can leave private state or an outstanding claim. Inspect the original
job before taking further action. Use `--resume` on the original state for
normal recovery and `--reconcile --expect FILE` to compare recorded evidence
offline. Omit `--require-declaration` for both, for `--prepare` and for private
Hub drills. Matching the same declaration again does not prevent a second job.

### Transfer and recovery

`hash-file` and `gzip` stream 1 byte to 512 MiB over SSH. Binary data stays
outside MCP. The worker reserves a private directory, checks the upload and
detaches on Linux. The Mac retains the input snapshot, output, receipt and
journal. It checks the returned digest and size (at most 513 MiB), then compares
the hash or the decompressed bytes against the snapshot. Budget disk space on
both hosts for input and output. Use `output.bin` only after verified completion.

The worker has a one-hour command timeout. An attached controller waits up to
60 seconds per pending response. It renews before downloading when the live
lease has ten minutes or less remaining. Both types of renewal count toward a
shared limit of 60 across all invocations. File
transfers have an eight-minute budget plus the requested wait. A parked or
disconnected controller cannot renew the lease. Resume before `lease` in
`state.json` expires. The immutable submission manifest stays at v1 while
the journal tracks renewed claim versions. A missing receipt never authorizes
resubmission. Preserve state for manual reconciliation if the lease expires,
the worker reports failure or the controller stops in `completing`. A failed
worker removes bulk files and leaves its failure marker for inspection. An
interrupted upload needs a fresh submission only after reconciliation. There
is no byte-offset resume or automatic takeover. A successful ACK removes
the remote result. A lost ACK response can be retried with `--resume`.

### Offline reconciliation

With the controller stopped, replace `--resume` with `--reconcile` on the
same command (including the original mode, node and state directory). This
takes the existing lock and checks the enabled profile, snapshot, checkout
HEAD, claim version and any saved receipt and output. In project mode it also
compares the recorded checkout and Hub URL and checks the current input.
It never starts or calls a Hub, contacts the worker, renews, fetches, releases,
acknowledges or edits the journal. Both worker protocols lack a status query.

The JSON report (`tachi.edge.reconciliation.v1`) distinguishes local consistency
from remote or Hub confirmation. The lease timestamp and any evaluation ID
are journal records. A submitted job may never have reached the worker.
Exit 0 means a report is available, including for expired claim leases or ambiguous completions.
Read `next_step` before acting.

- `resume_original` permits trying the existing `--resume` checks while the
  lease is live. If the worker already reported failure, preserve the state
  for manual inspection. An output without a receipt is unverified.
- `manual_reconciliation` covers an expired pending claim, exhausted renewals
  or `completing`, even with a valid receipt. At 59 renewals a file job needs
  more than 600 seconds left to fetch. Otherwise the pre-fetch heartbeat
  would exhaust the budget. A `completing` journal must have `output.bin`
  even if the controller stopped before saving the receipt. Missing output
  returns exit 2. Check the original job and Hub evaluation using the job
  and claim IDs. Never infer a new grant.
- `resume_ack` allows retrying the original terminal ACK via `--resume`.
  The claim was already released according to the journal. `none` means the
  journal already records ACK.

A busy, missing or inconsistent local state returns exit 2 with
`local=unverified`. Preserve it for inspection. Local consistency cannot
authenticate a rewritten journal or confirm current worker or Hub state.

## Opt-in Docker Edge pilot

Run from the repository root on a Mac with Python 3, Git and a Tachi binary.
Use trusted, private local paths and input you can share with the Linux host.
Configure a noninteractive SSH alias (here `pilot-edge`) with a known host key.
The host needs Python 3, Docker access and trusted images already installed.
The jobs run on CPU with container networking disabled and no host bind mounts.

With `--tachi`, each job gets its own Mac Hub data, synthetic Git workspace and MCP identities.
The Mac checks the local verifier profile before dispatch. This role provides
no worker authentication on Linux. The host receives the input and manifest
over SSH and needs no Tachi credentials.

### Pin the images and run a job

Replace the example image names with trusted local images on the SSH host.
Check each image ID (`sha256:` followed by 64 lowercase hex digits) against
your approved builds before dispatch. The tools image must contain
`/usr/bin/sha256sum` and `/usr/bin/sort`, and the compiler image needs
`/usr/bin/gcc` and GNU coreutils `/usr/bin/timeout`. Omit unwanted jobs from
the profile.

```sh
umask 077
pilot=$(mktemp -d "$HOME/tachi-edge.XXXXXXXX")
tools=$(ssh -oBatchMode=yes -oStrictHostKeyChecking=yes pilot-edge "docker image inspect --format '{{.Id}}' pilot-tools:local")
compiler=$(ssh -oBatchMode=yes -oStrictHostKeyChecking=yes pilot-edge "docker image inspect --format '{{.Id}}' pilot-gcc:local")
cat > "$pilot/node.json" <<EOF
{
  "schema": "tachi.edge.node.v1",
  "node": "pilot",
  "host": "pilot-edge",
  "enabled": true,
  "role": "verifier",
  "jobs": {"sha256": "$tools", "sort-lines": "$tools", "c-check": "$compiler"}
}
EOF
```

Use a new, nonexistent `--state` path for each job. This example parks after
submission so you can exercise recovery. Omit `--park` for a single invocation.

```sh
printf 'pear\napple\n' > "$pilot/lines"
python3 scripts/tachi_edge.py --tachi /absolute/candidate \
  --node "$pilot/node.json" --state "$pilot/state" \
  --job sort-lines --input "$pilot/lines" --park
```

After `status=parked v1`, resume before the lease in `state.json` expires.

```sh
python3 scripts/tachi_edge.py --tachi /absolute/candidate \
  --node "$pilot/node.json" --state "$pilot/state" --resume
cat "$pilot/state/output.bin"
```

Expect `status=verified v3 ack=confirmed` and two lines, `apple` then `pear`.
The state directory retains private Hub data, `input.bin`, `output.bin`,
`receipt.json` and `state.json` until you remove it.

Inline sha256, sort-lines and c-check inputs must be 1–65,536 bytes. For `sort-lines`, terminate every record
with LF and exclude NUL. The Mac recomputes the bytewise sort or SHA-256
checksum and compares the exact output. For `c-check`, supply UTF-8 C11
source without preprocessing directives or line splices. The input check
rejects `#`, `%:` and `??` even in comments and string literals. Inside the
container, `timeout` sends TERM after 20 seconds and KILL one second later
if needed. A timeout is an infrastructure failure and produces no verdict.
The Mac records only the remote syntax check verdict. Compiler rejection yields
`status=rejected`, exit 1 and empty output. No diagnostics are returned.

### Recovery limits

Submit, fetch and ACK use separate SSH sessions. There is no durable queue.
The Mac stops the private Hub before each SSH exchange and reopens the same
Hub home after fetching the receipt. If the CLI exits abruptly during an MCP
step, allow the Hub to shut down after 10 seconds of inactivity before resuming.
If submission is uncertain, use `--resume` with the original profile and state.
It fetches the saved receipt without launching Docker again. Recovery needs
the same authorized node, host, image, input snapshot, workspace HEAD and
live claim at version 1. Missing remote scratch, an expired lease or a
mismatch stops recovery. Preserve the evidence and reconcile manually
before considering another run.

After verification the Mac renews the claim, records completion, releases
the claim and checks one advisory delivery despite replay. Mailbox messages
grant no execution authority. An interrupted `completing` phase requires
manual reconciliation. Only after `terminal` does the Mac ACK removal of
the remote receipt. Resume can retry that ACK without repeating completion.

### Legacy checksum drill

To count container starts, run this observer on Linux before the drill.

```sh
docker events --filter label=tachi.dogfood=edge-checksum --filter event=start
```

On the Mac, use the pinned tools ID above for one 16 KiB random checksum job.

```sh
python3 scripts/dogfood_docker_edge.py --tachi /absolute/candidate \
  --ssh-host pilot-edge --image "$tools"
```

Expect one container start. This wrapper uses temporary local state that
disappears on exit. Use the generic CLI for resumable jobs. Neither path
establishes production gateway enrollment or a GitHub verdict.
