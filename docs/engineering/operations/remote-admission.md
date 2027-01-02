# Remote admission gateway

The gateway authenticates enrolled remote peers over mutual TLS and records
`mtls-peer/v1` evidence in the Product admission ledger. Its task endpoint
defaults to durable refusals. Operators can separately configure destination
admission or supervised execution for bounded jobs. See the
[destination modes and receipts](remote-task-receipts.md#configure-the-destination).

## Operator configuration

Use an explicit JSON file with `schema_version: "tachi.remote_gateway.v1"`.
The following values illustrate the shape and must be replaced with enrolled
identities, real certificate paths and public-key digests before use:

```json
{
  "schema_version": "tachi.remote_gateway.v1",
  "agent_identity_id": "agent-mac-gateway",
  "host_id": "mac-host",
  "issuer_id": "owner-gateway-issuer",
  "trust_domain": "owner-work",
  "home": "/var/lib/tachi-gateway",
  "bind": "127.0.0.1:6920",
  "certificate": "/var/lib/tachi-gateway/tls/gateway.pem",
  "private_key": "/var/lib/tachi-gateway/tls/gateway-key.pem",
  "peer_ca": "/var/lib/tachi-gateway/tls/owner-ca.pem",
  "peers": [
    {
      "agent_identity_id": "agent-cloud-lead",
      "host_id": "cloud-host",
      "public_key_sha256": "<64 lowercase hex digits of the peer DER SPKI>",
      "endpoint": null
    }
  ]
}
```

The configured home is the explicit Product runtime home; the existing store
is `home/global.db`. No project or implicit default store is selected. An older
store still requires the existing explicit `--allow-schema-migration` flag.
The original admission method changed no schema. The Product store now uses
v48, including review results. Portable remains at v44. Test against an
isolated home or an authorized stopped copy, never an incidental live user store.

The home, config and private key must belong to the gateway OS account and have
no group/other permissions (`0700` directory, `0600` files). Certificate and CA
files may be readable but must be owned by that account and not group/other
writable. Operator files are bounded to 64 KiB and opened without following a
final symlink. Unknown fields and ambiguous key/identity enrollments are refused.
The initial platform boundary uses Unix ownership/permissions; other platforms
need their own verified protection adapter before running this gateway.

An enrollment maps one public key to one stable identity and host in the
configured trust domain. Obtain the public-key digest without reading a private
key:

```bash
openssl x509 -in peer.pem -pubkey -noout |
  openssl pkey -pubin -outform DER |
  openssl dgst -sha256
```

Both sides need certificates trusted by the configured owner CA. Servers need
the endpoint DNS/IP in their certificate; peers need client-auth usage. The
chain must cover the entire fifteen-minute admission window. Connections use
TLS 1.3, with session resumption disabled so a new admission has a fresh proof
of key possession. Identity headers and model/carrier labels have no effect.

## Serve and probe

```bash
tachi a2a remote serve --config /absolute/gateway.json
tachi a2a remote probe --config /absolute/origin.json --peer agent-mac-gateway
```

The origin has its own identity/certificate/config and a reciprocal peer entry
with the destination's public-key digest and HTTPS origin in `endpoint`.
Endpoint URLs cannot contain credentials, query strings or a non-root path.
The client checks the CA, hostname and enrolled destination SPKI during TLS,
before sending an HTTP request. It disables redirects and ambient proxies,
then checks the response identity, host, domain and method/version bindings.

Authenticated `GET /health` reports the caller's admission and connection IDs.
Its `execution` field is `enabled` in `execute` mode and `unavailable` in
both `refusal_only` and `admit_only`. The authenticated AgentCard describes
the configured mode. An individual job's receipts record whether it was
admitted or started.
No `/mcp`, Vault or arbitrary local router is mounted. `--global-db`,
`--project-db`, `--profile` and `--daemon` are rejected for this entry point;
the explicit gateway config owns those choices. Project/user dotenv startup
and the normal daemon proxy are not used.

The gateway caps admitted connections at 64 and handshakes in flight at 32,
bounds handshake/header waits, and ends a connection after its fifteen-minute
admission lifetime. A connection that has not completed TLS can only hold a
handshake slot, so unauthenticated peers cannot occupy the admitted slots. An
`accept` failure of the listener itself is logged and retried after a short
pause instead of ending the process; a peer that closes first is ignored.
Admission and every `/rpc` operation do their SQLite work on the blocking
pool, never on a Tokio worker. Each protected request rechecks certificate
validity and current durable admission. Database expiry/revocation remains
authoritative even while TLS stays open.

The gateway writes structured events to stderr; stdout carries its JSON
control lines. For peers that fail the handshake, are not enrolled or find the
gateway busy, at most twenty events per second are written. They carry the
peer address, a static reason and the first 16 hex digits of the presented
public-key digest, so an operator can recognize or enroll the peer; they never
carry request bytes, headers or key material. Admitted peers and refused RPCs
are logged with the peer identity and the JSON-RPC code. `RUST_LOG` selects
the level.

## Signed project presence

By default, peers cannot read or publish project activity. To enable a one-way
observation, the source operator adds `presence_export` to the reader's
existing peer entry. The reader adds `presence_import` and an HTTPS `endpoint`
to its entry for that source. Both sides keep their existing identity and key
pins. Job grants do not enable either direction.

| Peer entry | Additional fields |
| --- | --- |
| Source, for the reader | `"presence_export": ["api-remote-42"]` |
| Reader, for the source | `"endpoint": "https://source.example:6920", "presence_import": [{"local_project":"api-local-17","remote_project":"api-remote-42"}]` |

Use the exact canonical project recorded on each host's WorkClaim. Local
checkout paths can give the same repository different names. Each local
project can select one source. Each peer accepts at most 64 mappings and 64
exports. Changing the mapping requires a gateway restart.

The gateway reads the selected `origin_database` or its own `home/global.db`.
To use claims from the ordinary daemon, select its existing global database
under the protected home. Use the same protected home for the importing
gateway and its trusted local daemon. On Unix the gateway creates a mode
`0600` `presence.sock` there when imports are configured. The full socket
path must fit the host's Unix socket path limit. The daemon asks for its local
project over this socket. It never loads the gateway signing key. Only the
gateway's TLS endpoint may be forwarded. Worker isolation still requires the
separate OS and API authority checks in [#2428](https://github.com/kckylechen1/Tachi/issues/2428).

After initializing both gateway ledgers, the reader operator can check a mapping
without creating a local claim or opening a new store.

```bash
tachi a2a remote presence --config /absolute/reader.json \
  --peer agent-source-gateway --project api-local-17
```

Each pull performs a pinned health check, then sends a fresh challenge to
`POST /presence`. The source signs the closed `tachi.presence_sync/v1` snapshot
with its TLS leaf key. The reader verifies the signature against the pinned
TLS peer and checks the nonce, trust domain, both identities, hosts, public
key digests, project, time window and key retirement in both ledgers when
configured. A response carries at most 32 active claims and 32 KiB. Each
claim includes an ID, observed agent label, mode, state, heartbeat and lease
expiry. Branch and commit are optional. Omitted rows set `truncated`. Paths,
file scopes, transcripts and memory bodies stay local.

For an admitted reader holding a current local project claim, unfiltered
`tachi_task(action="board")` can include `remote_presence`. Where already
accessible, untargeted `peer_query(noun="presence")` places the observation
under `result.remote_presence`. Neither changes local counts, grants a claim,
identifies a callback target, or proves completion. The signer attests to a
gateway observation. Individual claimants and their models receive no new
identity or authority.

The maximum lifetime is 30 seconds, shortened by the earliest lease expiry
or five-minute heartbeat deadline. Future clock skew is limited to five
seconds. Missing, stale, revoked and unverifiable observations mean unknown
availability. An empty snapshot does not prove availability. The CLI reports
a failed pull with a non-zero exit. Local views keep their own results and
report `status: unknown` on an unsuccessful pull. The field is omitted when
the local socket is absent or the gateway reports no mapping for the project.
The reader neither caches observations nor persists remote claims.

## Revoke an enrolled key

```bash
tachi a2a remote revoke --config /absolute/gateway.json \
  --admission admission-verified-EXACT-ID
```

The operator selects a real mTLS admission emitted by this issuer/domain.
The command appends to the existing revocation ledger. For `mtls-peer/v1`,
revoking one admission retires its SPKI key under that issuer: other current
connections using the key lose authority and fresh connections cannot restore
it. Existing receipts remain readable as history. Re-enrollment requires a new
key and an explicit enrollment update/restart; removing a config entry alone
is not the durable revocation operation. A never-used key can be removed from
configuration before any admission exists. `device-envelope/v1` retains its
original per-admission revocation semantics.

## Required host handoff before execution

Filesystem checks protect against other OS users, **not an unconfined worker
with the gateway's UID**. Run the gateway authority under a separately
protected account or an equivalently demonstrated kernel-confined single-owner
host boundary (`sandbox-exec` / `bwrap` denying gateway keys, daemon tokens,
user keychains, and external Unix sockets, paired with worker-only MCP port
confinement where a local daemon runs). A write-only sandbox, private HOME, or
unrestricted loopback address alone does not establish key confidentiality or
prevent use of an authority API. No self-reported isolation flag enables
execution.

For owner-Mac/DGX2 activation, record the candidate SHA, actual OS/sandbox
isolation verification, enrolled endpoint bindings (private-mesh Tailscale/WireGuard
address or persistent SSH pass-through tunnel — no custom public relay daemon
is required), certificate/key rotation policy, and worker attempts to read keys
or use the gateway's authority. Do not send credentials or private material to
public issues. Real Cloud→Mac and Mac→DGX2 job, refusal, cancellation and
cleanup acceptance remain tracked in #2428.

### Single-owner host setup checklist (Mac + DGX2)

1. **DGX2 `bwrap` AppArmor profile (Ubuntu 24.04+ / `apparmor_restrict_unprivileged_userns=1`)**:
   Non-setuid `/usr/bin/bwrap` requires user namespaces (`--unshare-user` + `--disable-userns`); never mark `bwrap` setuid root or globally disable userns restrictions. Install a per-binary AppArmor profile instead:
   ```text
   abi <abi/4.0>,
   include <tunables/global>
   profile bwrap /usr/bin/bwrap flags=(unconfined) {
     userns,
   }
   ```
   Save to `/etc/apparmor.d/bwrap`, load with `sudo apparmor_parser -r /etc/apparmor.d/bwrap`, then **restart** the Tachi gateway (`native_sandbox_available()` caches the probe result for the process lifetime).
2. **DGX2 PR ref sync**:
   Admission checks local Git objects and PR refs without running network fetches during RPC handling. Keep the destination checkout synchronized via an operator timer/cron:
   ```bash
   git -C /path/to/repo fetch origin '+refs/heads/*:refs/remotes/origin/*' '+refs/pull/*/head:refs/remotes/origin/pull/*/head'
   ```
3. **Owner Mac gateway home permissions & service `PATH`**:
   Ensure the gateway home directory is owner-private (`chmod 700 ~/.tachi` when sharing the owner home) and set an explicit `PATH` in the launchd/service environment that includes the installed `codex` / `opencode` / `node` binary directories.
4. **Private-mesh or SSH mTLS binding**:
   Bind `listen_addr` to the host's Tailscale/WireGuard address (restricting port `6920` via ACL to enrolled peers) or `127.0.0.1:6920` behind a persistent SSH TCP forward, with certificates matching the configured `public_endpoint` DNS name or IP.
5. **DGX2 `verify_pr` entrypoint**:
   Configure `verify_command` to point at an operator-owned copy of `scripts/tachi_verify_pr.py` (mode `0755`, owned by the gateway UID).

Portable/local verification uses the existing dogfood runner:

```bash
python3 scripts/dogfood_e2e.py --tachi /absolute/candidate/tachi --only remote-admission
```

The scenario uses temporary certificates and stores, exercises actual TLS and
the packaged CLI, and requires OpenSSL. Its evidence is transport/admission
behavior on that host, not owner-Mac deployment or agent-memory recall quality.

Origin `submit`, `resume`, `status` and `cancel` commands, explicit outbound grants and
the existing daemon database selection are documented in
[remote task receipts](remote-task-receipts.md#configure-and-submit-from-the-origin).
The gateway key-revocation ledger remains `home/global.db` even when origin
WorkClaims/submissions use the explicitly selected normal daemon database.
