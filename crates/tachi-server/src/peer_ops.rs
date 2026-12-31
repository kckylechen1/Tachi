//! S1 local peer-publication broker (#1016) — the daemon-side logic behind the
//! `peer_query` tool.
//!
//! ## What this is (and is deliberately not)
//!
//! `peer_query` answers a small, exhaustively-whitelisted set of *nouns* about
//! a peer session on the SAME host, over a self-asserted-local trust boundary
//! (`same_host_loopback_v1`): identity is taken on the caller's word, and the
//! surface is strictly advisory/read-only. Every noun not on the whitelist
//! below is DENIED, never silently routed (sol invariant 2).
//!
//! ## v1 whitelist (owner ruling 2026-07-17, "observe-only v1 of the
//! `tachi_peer` facade")
//!
//! - `presence` (S1, #1049) reads the local claims board. An untargeted
//!   request can also carry a separately labeled gateway observation (#1171).
//!   Only the local board participates in target resolution.
//! - `run` (this leaf) — resolves `target_session_client` to its active
//!   claim's `dispatch_id`, then reads that dispatch's run-dir
//!   `status.json` (the same safe projection `board`/`task_facade` already
//!   expose for a known dispatch_id — this noun only adds the
//!   session_client → dispatch_id resolution step) and tails its
//!   `progress.jsonl` as the "recent event ledger" the ruling asks for.
//!   Requires `target_session_client` — this noun addresses one specific
//!   peer, it is not a board scan. **`progress.jsonl` is NOT safe-by-source**
//!   (some writers append raw ACP message/thinking text or subprocess
//!   output-tails to it, see [`project_progress_event`]) — the tail is only
//!   safe because it is run through a strict allowlist projection before it
//!   ever leaves this process, not because of anything about the file itself.
//!
//! ## Deliberately NOT implemented in this leaf (flagged, not guessed)
//!
//! The ruling also names `checkpoint` and a generic "event ledger" reader.
//! Both still lack an admitted peer/project correlator: this legacy reader
//! excludes canonical-project claims in SQL. Checkpoint rows (`tachi_memory(action=
//! 'checkpoint')`) and `tachi_events` rows are BOTH project-routed (may live
//! in a per-project DB this daemon's `PeerPublicationRead::open_global`
//! cannot see — `event_ops::emit_event`'s `server.event_db_route(project)`),
//! and neither carries a `session_client`/`dispatch_id` correlator to resolve
//! "which project/rows belong to this peer" from a `target_session_client`
//! alone. Guessing "the caller's own current project" would risk leaking a
//! different project's checkpoints/events across the peer boundary — the
//! opposite of fail-closed. Landing this without a real correlator is out of
//! scope for this leaf; the `PeerNoun` whitelist below denies both nouns
//! rather than routing them through an unsafe guess.
//!
//! ## The read is structurally read-only, not read-only by convention
//!
//! The answer is produced through [`PeerPublicationRead`], which owns a
//! DEDICATED SQLite connection opened with `OpenFlags::SQLITE_OPEN_READ_ONLY`
//! (via [`memcore::MemoryStore::open_read_only`]). The type exposes only typed
//! projection methods — it never hands out a writable connection, and the
//! underlying handle rejects any write at the SQLite layer regardless. Two
//! independent guarantees, not one convention (sol invariant 1 / structural-
//! gate law).
//!
//! ## An expired row never masquerades as live
//!
//! The snapshot is read inside a single read-only transaction with the query
//! clock; the projection then re-applies the lazy TTL a SECOND time with the
//! render clock before serializing, so a claim that crossed the TTL horizon
//! between snapshot and render is emitted flagged `expired_during_render` and
//! excluded from the alive count — never counted as a live seat (sol invariant
//! 7). And a source that could not be read at all (DB locked, table missing,
//! cannot open) is reported `unavailable`, NEVER as an empty `count: 0` board
//! (sol invariant 3, the #1024 NULL lesson carried forward).

use memcore::MemoryStore;
use rusqlite::OptionalExtension;
use sha2::{Digest, Sha256};

use crate::claims_ops::{project_peer_presence, PeerPresenceProjection};
use crate::server_state::MemoryServer;
use crate::shared_defs::CLAIM_TTL_SECONDS;
use tachi_params::PeerQueryParams;

/// The peer-publication response contract this module emits.
const PEER_PUBLICATION_CONTRACT: &str = "peer-publication/v1";

/// Cap on how many trailing `progress.jsonl` lines a `run` read surfaces as
/// "recent events" — mirrors [`claims_ops`]'s `PRESENCE_BOARD_DISPLAY_CAP`
/// idiom (bounded advisory tail, not an unbounded dump).
const RECENT_EVENTS_DISPLAY_CAP: usize = 20;

/// The exhaustive noun whitelist (sol invariant 2). Adding a variant here
/// is the ONLY way to make a new noun routable — an unlisted noun can never be
/// answered, only `denied`.
enum PeerNoun {
    Presence,
    Run,
}

impl PeerNoun {
    /// Parse a caller-supplied noun against the exhaustive whitelist. Returns
    /// `None` for ANY value outside the whitelist (`outcomes`, `sticky`,
    /// `handoff`, `checkpoint`, `events`, `memories`, …) — the caller turns
    /// `None` into a `denied` response. `checkpoint`/`events` are deliberately
    /// absent — see the module doc's "Deliberately NOT implemented" section.
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "presence" => Some(PeerNoun::Presence),
            "run" => Some(PeerNoun::Run),
            _ => None,
        }
    }
}

/// A dedicated, structurally read-only view onto a daemon's memory store, used
/// to answer peer-publication reads without any path to mutate the store.
pub(crate) struct PeerPublicationRead {
    store: MemoryStore,
}

impl PeerPublicationRead {
    pub(crate) fn current(
        server: &MemoryServer,
        local: &crate::claims_ops::project_ownership::LocalProject,
    ) -> bool {
        let Ok(read) = Self::open_global(server) else {
            return false;
        };
        let Ok(tx) = read.store.connection().unchecked_transaction() else {
            return false;
        };
        memcore::db::session_claims::has_current_project_claim(
            &tx,
            &local.project,
            &local.identity,
            &local.connection_id,
            &jiff::Timestamp::now().to_string(),
        )
        .unwrap_or(false)
    }

    /// Open a dedicated read-only connection at `db_path`
    /// (`OpenFlags::SQLITE_OPEN_READ_ONLY`). Any failure (file missing, not a
    /// valid store, schema too new) is a `source unavailable` condition — the
    /// caller must never present it as an empty board.
    fn open_at(db_path: &str) -> Result<Self, String> {
        let store = MemoryStore::open_read_only(db_path).map_err(|e| e.to_string())?;
        Ok(Self { store })
    }

    /// Open a read-only view of this daemon's OWN global store (S1 is same-host,
    /// single daemon).
    pub(crate) fn open_global(server: &MemoryServer) -> Result<Self, String> {
        let path = server.global_db_path_buf();
        let path_str = path
            .to_str()
            .ok_or_else(|| format!("non-utf8 global db path: {}", path.display()))?;
        Self::open_at(path_str)
    }

    /// Read a presence snapshot through a SINGLE read-only transaction and
    /// project it into the peer-publication `result` shape.
    ///
    /// `now_query` is the snapshot clock used to filter live claims;
    /// `now_render` is the (>= `now_query`) render clock the projection uses to
    /// re-check the TTL a second time (see [`project_peer_presence`]).
    /// `target`, when `Some`, narrows the answer to that session's claim(s).
    ///
    /// This is the ONLY read path this type exposes. It borrows the connection
    /// immutably and never writes; combined with the read-only open flag, a
    /// write is impossible both by type and by the SQLite layer.
    fn read_presence(
        &self,
        target: Option<&str>,
        now_query: jiff::Timestamp,
        now_render: jiff::Timestamp,
        ttl_seconds: i64,
    ) -> Result<PeerPresenceProjection, String> {
        let conn = self.store.connection();
        // Single-transaction snapshot. `unchecked_transaction` needs only a
        // shared ref (the connection is never borrowed mutably here); on drop
        // it rolls back — there is nothing to commit on a read.
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        let now_iso = memcore::time_compat::rfc3339_compat(now_query);
        let mut candidates =
            memcore::db::session_claims::list_active_unbound_claims(&tx, &now_iso, ttl_seconds)
                .map_err(|e| e.to_string())?;
        drop(tx);

        if let Some(target) = target {
            candidates.retain(|claim| claim.session_client.as_deref() == Some(target));
        }
        Ok(project_peer_presence(&candidates, now_render, ttl_seconds))
    }

    /// Resolve one target session to exactly one live, locally-admitted
    /// AgentIdentity before teaching any response callback. A missing identity
    /// on even one matching row is unresolved rather than a seat fallback.
    fn resolve_active_peer_target(
        &self,
        target: &str,
        now_query: jiff::Timestamp,
        ttl_seconds: i64,
    ) -> Result<ResolvedPeerTarget, String> {
        let conn = self.store.connection();
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        let now_iso = memcore::time_compat::rfc3339_compat(now_query);
        let candidates =
            memcore::db::session_claims::list_active_unbound_claims(&tx, &now_iso, ttl_seconds)
                .map_err(|e| e.to_string())?;
        let matching = candidates
            .iter()
            .filter(|claim| claim.session_client.as_deref() == Some(target))
            .collect::<Vec<_>>();
        if matching.is_empty() {
            return Err(format!(
                "no active claim maps target '{target}' to an AgentIdentity"
            ));
        }
        if matching.iter().any(|claim| {
            claim
                .agent_identity_id
                .as_deref()
                .is_none_or(|identity| identity.trim().is_empty())
        }) {
            return Err(format!(
                "target '{target}' has an active claim without AgentIdentity evidence"
            ));
        }
        let identities = matching
            .iter()
            .filter_map(|claim| claim.agent_identity_id.as_deref())
            .collect::<std::collections::BTreeSet<_>>();
        if identities.len() != 1 {
            return Err(format!(
                "target '{target}' maps to conflicting active AgentIdentity rows"
            ));
        }
        let agent_identity_id = (*identities.iter().next().expect("one identity")).to_string();
        // Automatic callbacks are live addressing, unlike direct A2A respond:
        // the latter deliberately accepts historical locality evidence so an
        // offline peer can receive mail at its next briefing. Here the newest
        // admission row itself must still be local/current; a later unavailable
        // row revokes callback eligibility without erasing that history.
        let current_admission_state = tx
            .query_row(
                "SELECT state FROM identity_admissions
                 WHERE agent_identity_id=?1
                 ORDER BY created_at DESC,admission_id DESC LIMIT 1",
                [&agent_identity_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
            .ok_or_else(|| {
                format!(
                    "target '{target}' AgentIdentity '{agent_identity_id}' lacks a current admission"
                )
            })?;
        if current_admission_state != "self_asserted" {
            return Err(format!(
                "target '{target}' AgentIdentity '{agent_identity_id}' current admission is '{current_admission_state}', not same-host available"
            ));
        }
        let dispatch_id = matching.iter().find_map(|claim| claim.dispatch_id.clone());
        drop(tx);
        let peer_publication_id =
            stable_peer_publication_id(target, &agent_identity_id, dispatch_id.as_deref());
        Ok(ResolvedPeerTarget {
            agent_identity_id,
            identity_assurance: current_admission_state,
            dispatch_id,
            peer_publication_id,
        })
    }

    /// Test-only: attempt a raw write through the held connection to PROVE it is
    /// structurally read-only (the write must fail at the SQLite layer, and an
    /// independent read-write connection must observe the table unchanged).
    #[cfg(test)]
    fn attempt_write_for_test(&self, sql: &str) -> rusqlite::Result<usize> {
        self.store.connection().execute(sql, [])
    }
}

/// The presence read either produced a projection, or the source could not be
/// read at all. The two must NEVER collapse into one another — an unreadable
/// source is `unavailable`, not an empty board (sol invariant 3).
enum PresenceOutcome {
    Read(PeerPresenceProjection),
    Unavailable(String),
}

/// One of `run`'s two run-dir sub-sources (`status.json`, `progress.jsonl`
/// tail), read independently — one can succeed while the other is
/// unavailable, and that must stay visible rather than collapsing to a single
/// pass/fail bit (sol invariant 3, applied per-source).
enum RunSourceOutcome {
    Ok(serde_json::Value),
    Unavailable(String),
}

/// Outcome of a `noun=run` read for one `target`.
enum RunOutcome {
    /// Identity/addressing failed closed. The caller gets one typed error and
    /// no callback, even when the claims table itself was readable.
    RecipientUnresolved(String),
    /// Identity was resolved, but that active target has no dispatch artifact.
    NoActiveDispatch(ResolvedPeerTarget),
    /// A `dispatch_id` was resolved; its run-dir sources were (independently)
    /// attempted.
    Found {
        peer: ResolvedPeerTarget,
        dispatch_id: String,
        status: RunSourceOutcome,
        recent_events: RunSourceOutcome,
    },
}

#[derive(Debug, Clone)]
struct ResolvedPeerTarget {
    agent_identity_id: String,
    identity_assurance: String,
    dispatch_id: Option<String>,
    peer_publication_id: String,
}

fn stable_peer_publication_id(
    target: &str,
    agent_identity_id: &str,
    dispatch_id: Option<&str>,
) -> String {
    let canonical = format!(
        "{PEER_PUBLICATION_CONTRACT}\0run\0{target}\0{agent_identity_id}\0{}",
        dispatch_id.unwrap_or("")
    );
    format!("pp-{:x}", Sha256::digest(canonical.as_bytes()))
}

/// The ONLY keys a `run` noun's progress tail may ever surface (fix-round,
/// codex `codex-e0a3c` finding D). The module doc's original claim —
/// `progress.jsonl` carries "never raw prompt/transcript content" — does not
/// hold structurally: `acp_native/connection.rs`'s `acp_native_message`
/// events, `acpx/events.rs`'s `acpx_message` events, and
/// `dispatch/execution.rs`'s `subprocess_finished.output_tail` all append
/// raw ACP message/thinking text or subprocess stdout to this SAME file.
/// This projection is a strict ALLOWLIST, not a denylist of known-bad keys —
/// any key not in this list (`text`, `acp_event`, `acpx_event`, `agent`,
/// `output_tail`, `tachi_target`, …), from any current or future writer, is
/// dropped before the line ever leaves this process. This is the identical
/// trust posture the module doc already claims for `status.json`'s own
/// fields (advisory projection, never a transcript).
const PROGRESS_EVENT_PROJECTION_KEYS: &[&str] = &["event", "timestamp", "status", "dispatch_id"];
const RECENT_PROGRESS_MAX_BYTES: usize = 1024 * 1024;

/// Project one already-parsed progress-line JSON object down to
/// [`PROGRESS_EVENT_PROJECTION_KEYS`]. Returns `None` for a line that did not
/// parse to a JSON object at all (the fallback `raw_text` shape some writers
/// emit on unparseable subprocess output) — treated as malformed by the
/// caller, never smuggled through as an opaque non-object array element.
fn project_progress_event(value: &serde_json::Value) -> Option<serde_json::Value> {
    let obj = value.as_object()?;
    let mut projected = serde_json::Map::new();
    for key in PROGRESS_EVENT_PROJECTION_KEYS {
        if let Some(v) = obj.get(*key) {
            projected.insert((*key).to_string(), v.clone());
        }
    }
    Some(serde_json::Value::Object(projected))
}

/// Read `run_dir/progress.jsonl`'s trailing [`RECENT_EVENTS_DISPLAY_CAP`]
/// lines as the "recent event ledger" the #1016 v1 ruling asks for, projected
/// through [`project_progress_event`] so only the safe advisory subset ever
/// crosses the peer boundary. A line that fails to parse as JSON, or parses
/// but isn't a JSON object, is skipped from the tail AND logged via
/// `tracing::warn!` — visible in daemon logs rather than silently vanishing,
/// even though the best-effort tail itself stays lenient (one corrupt line
/// must not sink the whole read).
fn read_recent_progress_events(
    server: &MemoryServer,
    status: &serde_json::Value,
) -> RunSourceOutcome {
    let Some(run_dir) = status.get("run_dir").and_then(serde_json::Value::as_str) else {
        return RunSourceOutcome::Unavailable(
            "run status projection carried no run_dir".to_string(),
        );
    };
    let progress_path = std::path::Path::new(run_dir).join("progress.jsonl");
    let runs_root = crate::dispatch_ops::runs_dir_for_server(server);
    let raw = match crate::dispatch_ops::read_text_file_within(
        &runs_root,
        &progress_path,
        RECENT_PROGRESS_MAX_BYTES,
    ) {
        Ok(Some(raw)) => raw,
        Ok(None) => {
            return RunSourceOutcome::Unavailable(format!("{} not found", progress_path.display()))
        }
        Err(err) => {
            return RunSourceOutcome::Unavailable(format!(
                "read {}: {err}",
                progress_path.display()
            ))
        }
    };
    // Newest-first while capping, then restore chronological (oldest-first)
    // order — the same shape a caller reading the raw file top-to-bottom
    // would see for its trailing window.
    let mut tail: Vec<serde_json::Value> = raw
        .lines()
        .rev()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            let parsed = match serde_json::from_str::<serde_json::Value>(trimmed) {
                Ok(parsed) => parsed,
                Err(err) => {
                    tracing::warn!(
                        path = %progress_path.display(),
                        error = %err,
                        "peer_query noun=run: skipping malformed progress.jsonl line"
                    );
                    return None;
                }
            };
            let Some(projected) = project_progress_event(&parsed) else {
                tracing::warn!(
                    path = %progress_path.display(),
                    "peer_query noun=run: skipping non-object progress.jsonl line"
                );
                return None;
            };
            Some(projected)
        })
        .take(RECENT_EVENTS_DISPLAY_CAP)
        .collect();
    tail.reverse();
    RunSourceOutcome::Ok(serde_json::Value::Array(tail))
}

/// `noun=run` entry point: resolve `target` to a `dispatch_id` through the
/// claims source, then independently read that dispatch's `status.json` (via
/// the SAME safe projection `board`/`task_facade` already expose for a known
/// dispatch_id — this only adds the session_client resolution step) and
/// `progress.jsonl` tail.
fn read_run(
    server: &MemoryServer,
    target: &str,
    now_query: jiff::Timestamp,
    ttl_seconds: i64,
) -> RunOutcome {
    let read = match PeerPublicationRead::open_global(server) {
        Ok(read) => read,
        Err(err) => return RunOutcome::RecipientUnresolved(err),
    };
    let peer = match read.resolve_active_peer_target(target, now_query, ttl_seconds) {
        Ok(peer) => peer,
        Err(err) => return RunOutcome::RecipientUnresolved(err),
    };
    let dispatch_id = match peer.dispatch_id.clone() {
        Some(id) => id,
        None => return RunOutcome::NoActiveDispatch(peer),
    };
    let status = match crate::dispatch_ops::collect_run_task_for_server(server, &dispatch_id) {
        Ok(Some(value)) => RunSourceOutcome::Ok(value),
        Ok(None) => RunSourceOutcome::Unavailable(format!(
            "run_dir/status.json not found for dispatch_id {dispatch_id}"
        )),
        Err(error) => RunSourceOutcome::Unavailable(error),
    };
    let recent_events = match &status {
        RunSourceOutcome::Ok(value) => read_recent_progress_events(server, value),
        RunSourceOutcome::Unavailable(_) => {
            RunSourceOutcome::Unavailable("run status unreadable; progress not attempted".into())
        }
    };
    RunOutcome::Found {
        peer,
        dispatch_id,
        status,
        recent_events,
    }
}

/// Advisory "how to actually get a reply" pointer, attached only after the
/// target has resolved to one active same-host admitted AgentIdentity. MCP is
/// client→server, so the callback teaches the durable A2A mailbox rather than
/// claiming it can interrupt a live peer turn.
fn turn_boundary_callback(peer: &ResolvedPeerTarget) -> serde_json::Value {
    serde_json::json!({
        "mechanism": "tachi_a2a",
        "action": "respond",
        "recipient_agent_identity_id": peer.agent_identity_id,
        "subject_ref": format!("peer_publication:{}", peer.peer_publication_id),
        "kind": "turn_response/v1",
        "required": ["text", "idempotency_key"],
        "note": "The response is same-host advisory text delivered at the recipient's next briefing; it grants no work or execution authority.",
    })
}

#[cfg(test)]
fn handle_peer_query(server: &MemoryServer, params: PeerQueryParams) -> Result<String, String> {
    render_peer_query(server, params, None)
}

/// A denied noun or unreadable source returns a structured envelope.
pub(crate) fn render_peer_query(
    server: &MemoryServer,
    params: PeerQueryParams,
    remote_presence: Option<crate::remote_a2a::PendingObservation>,
) -> Result<String, String> {
    let now_query = jiff::Timestamp::now();
    let snapshot_at = memcore::time_compat::rfc3339_compat(now_query);
    let target = params
        .target_session_client
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    // sol invariant 2: exhaustive noun whitelist — anything not on the
    // whitelist is denied before any source is touched.
    let noun = params.noun.trim().to_ascii_lowercase();
    let envelope = match PeerNoun::parse(&noun) {
        None => {
            let answered_at = memcore::time_compat::rfc3339_compat(jiff::Timestamp::now());
            denied_envelope(&noun, target.as_deref(), &snapshot_at, &answered_at)
        }
        Some(PeerNoun::Presence) => {
            let read = PeerPublicationRead::open_global(server);
            let now_render = jiff::Timestamp::now();
            let answered_at = memcore::time_compat::rfc3339_compat(now_render);
            let outcome = match read {
                Ok(read) => match read.read_presence(
                    target.as_deref(),
                    now_query,
                    now_render,
                    CLAIM_TTL_SECONDS,
                ) {
                    Ok(projection) => PresenceOutcome::Read(projection),
                    Err(err) => PresenceOutcome::Unavailable(err),
                },
                Err(err) => PresenceOutcome::Unavailable(err),
            };
            let mut envelope =
                presence_envelope(target.as_deref(), &snapshot_at, &answered_at, outcome);
            if let Some(value) = remote_presence
                .filter(|_| target.is_none() && envelope["status"] == "ok")
                .and_then(|pending| pending.render(server))
            {
                envelope["result"]["remote_presence"] = value;
            }
            envelope
        }
        Some(PeerNoun::Run) => {
            let answered_at = memcore::time_compat::rfc3339_compat(jiff::Timestamp::now());
            match target.as_deref() {
                None => target_required_envelope(&noun, &snapshot_at, &answered_at),
                Some(t) => {
                    let outcome = read_run(server, t, now_query, CLAIM_TTL_SECONDS);
                    run_envelope(t, &snapshot_at, &answered_at, outcome)
                }
            }
        }
    };

    serde_json::to_string(&envelope).map_err(|e| e.to_string())
}

/// The `target` block, identical across every status: same-host locality and
/// the self-asserted-local trust label the S1 contract fixes.
fn target_block(session_client: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "locality": "same_host",
        "session_client": session_client,
        "identity_assurance": "self_asserted_local",
    })
}

/// A `denied` envelope: the noun was not on the exhaustive whitelist. No source
/// is listed (none was consulted) and `result` is empty — the response can
/// never carry another noun's payload keys (sol kill-test 6).
fn denied_envelope(
    noun: &str,
    target: Option<&str>,
    snapshot_at: &str,
    answered_at: &str,
) -> serde_json::Value {
    serde_json::json!({
        "contract": PEER_PUBLICATION_CONTRACT,
        "status": "denied",
        "target": target_block(target),
        "snapshot": {
            "snapshot_at": snapshot_at,
            "answered_at": answered_at,
            "sources": [],
        },
        "result": {},
        "errors": [ {
            "noun": noun,
            "code": "noun_not_whitelisted",
            "message": format!(
                "peer_query noun '{noun}' is not routable; the exhaustive whitelist is: presence, run"
            ),
        } ],
    })
}

/// A `denied` envelope specific to a noun that requires `target_session_client`
/// (it addresses one specific peer, not a board scan) when the caller omitted
/// it. Distinct error code from `noun_not_whitelisted` — the noun IS routable,
/// the call is just missing the addressing field it needs.
fn target_required_envelope(noun: &str, snapshot_at: &str, answered_at: &str) -> serde_json::Value {
    serde_json::json!({
        "contract": PEER_PUBLICATION_CONTRACT,
        "status": "denied",
        "target": target_block(None),
        "snapshot": {
            "snapshot_at": snapshot_at,
            "answered_at": answered_at,
            "sources": [],
        },
        "result": {},
        "errors": [ {
            "noun": noun,
            "code": "target_required",
            "message": format!(
                "peer_query noun '{noun}' requires target_session_client — it addresses one specific peer, not a board scan"
            ),
        } ],
    })
}

/// A `run` envelope: resolves `target` to a `dispatch_id` via the claims
/// source, then reads that dispatch's `status.json`/`progress.jsonl`
/// independently. Overall `status` mirrors the `run_status` source
/// specifically (an unreadable `progress` tail alone does not flip the whole
/// answer to `unreachable` — it is a secondary, independently-reported
/// source, same idiom as presence's `expired_during_render` staying visible
/// rather than collapsing the whole board).
fn run_envelope(
    target: &str,
    snapshot_at: &str,
    answered_at: &str,
    outcome: RunOutcome,
) -> serde_json::Value {
    match outcome {
        RunOutcome::RecipientUnresolved(err) => serde_json::json!({
            "contract": PEER_PUBLICATION_CONTRACT,
            "status": "unreachable",
            "target": target_block(Some(target)),
            "snapshot": {
                "snapshot_at": snapshot_at,
                "answered_at": answered_at,
                "sources": [ { "name": "claims", "state": "unavailable", "as_of": serde_json::Value::Null } ],
            },
            "result": {},
            "errors": [ {
                "name": "claims",
                "code": "recipient_unresolved",
                "message": err,
            } ],
        }),
        RunOutcome::NoActiveDispatch(peer) => serde_json::json!({
            "contract": PEER_PUBLICATION_CONTRACT,
            "status": "ok",
            "peer_publication_id": peer.peer_publication_id,
            "recipient_agent_identity_id": peer.agent_identity_id,
            "recipient_identity_assurance": peer.identity_assurance,
            "target": target_block(Some(target)),
            "snapshot": {
                "snapshot_at": snapshot_at,
                "answered_at": answered_at,
                "sources": [ { "name": "claims", "state": "empty", "as_of": serde_json::Value::Null } ],
            },
            "result": {
                "dispatch_id": serde_json::Value::Null,
                "status": serde_json::Value::Null,
                "recent_events": serde_json::Value::Null,
            },
            "errors": [],
            "turn_boundary_callback": turn_boundary_callback(&peer),
        }),
        RunOutcome::Found {
            peer,
            dispatch_id,
            status,
            recent_events,
        } => {
            let (status_state, status_value, status_err) = match status {
                RunSourceOutcome::Ok(value) => ("ok", Some(value), None),
                RunSourceOutcome::Unavailable(err) => ("unavailable", None, Some(err)),
            };
            let (events_state, events_value, events_err) = match recent_events {
                RunSourceOutcome::Ok(value) => {
                    let is_empty = value.as_array().map(Vec::is_empty).unwrap_or(true);
                    (if is_empty { "empty" } else { "ok" }, Some(value), None)
                }
                RunSourceOutcome::Unavailable(err) => ("unavailable", None, Some(err)),
            };
            let overall_status = if status_state == "unavailable" {
                "unreachable"
            } else {
                "ok"
            };
            let mut errors = Vec::new();
            if let Some(err) = status_err {
                errors.push(serde_json::json!({
                    "name": "run_status",
                    "code": "source_unavailable",
                    "message": err,
                }));
            }
            if let Some(err) = events_err {
                errors.push(serde_json::json!({
                    "name": "progress",
                    "code": "source_unavailable",
                    "message": err,
                }));
            }
            serde_json::json!({
                "contract": PEER_PUBLICATION_CONTRACT,
                "status": overall_status,
                "peer_publication_id": peer.peer_publication_id,
                "recipient_agent_identity_id": peer.agent_identity_id,
                "recipient_identity_assurance": peer.identity_assurance,
                "target": target_block(Some(target)),
                "snapshot": {
                    "snapshot_at": snapshot_at,
                    "answered_at": answered_at,
                    "sources": [
                        { "name": "claims", "state": "ok", "as_of": serde_json::Value::Null },
                        { "name": "run_status", "state": status_state, "as_of": serde_json::Value::Null },
                        { "name": "progress", "state": events_state, "as_of": serde_json::Value::Null },
                    ],
                },
                "result": {
                    "dispatch_id": dispatch_id,
                    "status": status_value,
                    "recent_events": events_value,
                },
                "errors": errors,
                "turn_boundary_callback": turn_boundary_callback(&peer),
            })
        }
    }
}

/// A presence envelope. `ok`/`empty` only when the source was actually read;
/// an unreadable source is `unavailable` with an empty `result` — never a
/// `count: 0` board (sol invariant 3).
fn presence_envelope(
    target: Option<&str>,
    snapshot_at: &str,
    answered_at: &str,
    outcome: PresenceOutcome,
) -> serde_json::Value {
    match outcome {
        PresenceOutcome::Read(projection) => {
            let alive = projection
                .board
                .get("count")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let had_any_candidate = alive > 0 || !projection.expired_during_render.is_empty();
            // `empty` is legal ONLY when the read succeeded and there were zero
            // rows of any kind; if rows existed but all expired during render,
            // that is `ok` with a zero alive count, not `empty`.
            let source_state = if had_any_candidate { "ok" } else { "empty" };
            serde_json::json!({
                "contract": PEER_PUBLICATION_CONTRACT,
                "status": "ok",
                "target": target_block(target),
                "snapshot": {
                    "snapshot_at": snapshot_at,
                    "answered_at": answered_at,
                    "sources": [ {
                        "name": "presence",
                        "state": source_state,
                        "as_of": projection.as_of,
                    } ],
                },
                "result": {
                    "board": projection.board,
                    "expired_during_render": projection.expired_during_render,
                },
                "errors": [],
            })
        }
        PresenceOutcome::Unavailable(err) => serde_json::json!({
            "contract": PEER_PUBLICATION_CONTRACT,
            "status": "unreachable",
            "target": target_block(target),
            "snapshot": {
                "snapshot_at": snapshot_at,
                "answered_at": answered_at,
                "sources": [ {
                    "name": "presence",
                    "state": "unavailable",
                    "as_of": serde_json::Value::Null,
                } ],
            },
            "result": {},
            "errors": [ {
                "name": "presence",
                "code": "source_unavailable",
                "message": err,
            } ],
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use memcore::{ClaimState, SessionClaim};
    use std::str::FromStr;

    fn ts(iso: &str) -> jiff::Timestamp {
        jiff::Timestamp::from_str(iso).unwrap()
    }

    /// A claim whose `heartbeat_at` is `iso`. `session_client` lets a test
    /// target-filter.
    fn claim(claim_id: &str, session_client: &str, heartbeat_iso: &str) -> SessionClaim {
        SessionClaim {
            claim_id: claim_id.to_string(),
            session_client: Some(session_client.to_string()),
            issue_ref: Some(format!("org/repo#{claim_id}")),
            flow_id: None,
            dispatch_id: None,
            branch: "feat/x".to_string(),
            worktree_path: None,
            declared_file_scope: None,
            agent_identity_id: None,
            role: None,
            mode: None,
            expected_head: None,
            lease_expires_at: None,
            transition_version: 0,
            exec_env_id: None,
            orphaned_at: None,
            state: ClaimState::Active,
            release_reason: None,
            created_at: heartbeat_iso.to_string(),
            heartbeat_at: heartbeat_iso.to_string(),
            released_at: None,
        }
    }

    /// Recursively collect every object KEY that appears anywhere in `value`.
    fn all_keys(value: &serde_json::Value, out: &mut std::collections::BTreeSet<String>) {
        match value {
            serde_json::Value::Object(map) => {
                for (k, v) in map {
                    out.insert(k.clone());
                    all_keys(v, out);
                }
            }
            serde_json::Value::Array(items) => {
                for v in items {
                    all_keys(v, out);
                }
            }
            _ => {}
        }
    }

    /// Nouns of the OTHER (non-presence) publication surfaces S1 must never
    /// leak — the minimal version of sol kill-test 6. If any of these ever
    /// appears as a response key, presence answering has bled another noun's
    /// payload into the envelope.
    const FORBIDDEN_NOUN_KEYS: &[&str] = &[
        "memories",
        "memory",
        "vault",
        "secrets",
        "credentials",
        "precedents",
        "outcomes",
        "sticky",
        "handoff",
        "checkpoint",
    ];

    fn assert_no_forbidden_keys(envelope: &serde_json::Value) {
        let mut keys = std::collections::BTreeSet::new();
        all_keys(envelope, &mut keys);
        for forbidden in FORBIDDEN_NOUN_KEYS {
            assert!(
                !keys.contains(*forbidden),
                "peer-publication envelope must never carry another noun's key '{forbidden}': keys={keys:?}"
            );
        }
    }

    // ── ① structural read-only: no write path, and the handle rejects writes ─

    #[test]
    fn peer_read_connection_is_structurally_read_only_table_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("peer.db");
        let db_str = db.to_str().unwrap();

        // Seed one claim through a read-write store, then drop it.
        {
            let store = MemoryStore::open(db_str).unwrap();
            memcore::insert_claim(
                store.connection(),
                &memcore::NewSessionClaim {
                    claim_id: "seed-1".to_string(),
                    session_client: Some("codex".to_string()),
                    issue_ref: Some("org/repo#1".to_string()),
                    flow_id: None,
                    dispatch_id: None,
                    branch: "feat/x".to_string(),
                    declared_file_scope: None,
                    created_at: memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
                },
            )
            .unwrap();
        }

        let read = PeerPublicationRead::open_at(db_str).unwrap();

        // The projection read works…
        let now = jiff::Timestamp::now();
        let projection = read
            .read_presence(None, now, now, CLAIM_TTL_SECONDS)
            .expect("read-only presence read must succeed");
        assert_eq!(
            projection.board["count"].as_u64().unwrap(),
            1,
            "the seeded claim must be visible through the read-only view"
        );

        // …but a write through the SAME handle fails at the SQLite layer.
        let write = read.attempt_write_for_test(
            "INSERT INTO session_claims (claim_id, branch, state, created_at, heartbeat_at) \
             VALUES ('injected', '', 'active', '2026-07-12T00:00:00Z', '2026-07-12T00:00:00Z')",
        );
        assert!(
            write.is_err(),
            "a write through the peer read-only connection must be rejected structurally"
        );

        // And an independent read-write connection confirms the table is
        // unchanged — the failed write left no row behind.
        let verify = MemoryStore::open(db_str).unwrap();
        let count: i64 = verify
            .connection()
            .query_row("SELECT COUNT(*) FROM session_claims", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1, "no row may be written through the read-only view");
    }

    // ── ② source unavailable (bad/missing DB) is never an empty count:0 board ─

    #[test]
    fn missing_db_is_unavailable_not_empty() {
        // Opening a nonexistent path is a source-unavailable condition.
        let err = PeerPublicationRead::open_at("/nonexistent/path/to/peer.db");
        assert!(err.is_err(), "opening a missing DB must fail");

        let envelope = presence_envelope(
            None,
            "2026-07-12T00:00:00Z",
            "2026-07-12T00:00:01Z",
            PresenceOutcome::Unavailable(err.err().unwrap()),
        );
        assert_eq!(envelope["status"], "unreachable");
        let source = &envelope["snapshot"]["sources"][0];
        assert_eq!(
            source["state"], "unavailable",
            "an unreadable source must be `unavailable`, never `empty`"
        );
        // sol invariant 3: no count:0 board masquerading for an unreadable source.
        assert!(
            envelope["result"].get("board").is_none(),
            "unavailable result must not carry a board (no fabricated count:0): {envelope}"
        );
        assert_no_forbidden_keys(&envelope);
    }

    #[test]
    fn genuinely_empty_is_empty_not_unavailable() {
        // Read succeeded, zero candidates → `empty` with a real count:0 board.
        let projection = project_peer_presence(&[], ts("2026-07-12T00:00:00Z"), CLAIM_TTL_SECONDS);
        let envelope = presence_envelope(
            None,
            "2026-07-12T00:00:00Z",
            "2026-07-12T00:00:00Z",
            PresenceOutcome::Read(projection),
        );
        assert_eq!(envelope["status"], "ok");
        assert_eq!(envelope["snapshot"]["sources"][0]["state"], "empty");
        assert_eq!(envelope["result"]["board"]["count"], 0);
    }

    // ── ③ six live claims → 5-row board + count 6 + overflow 1 ───────────────

    #[test]
    fn six_live_claims_yield_five_rows_count_six_overflow_one() {
        let now = ts("2026-07-12T12:00:00Z");
        // All six heartbeats are well within TTL of `now`.
        let candidates: Vec<SessionClaim> = (0..6)
            .map(|i| {
                claim(
                    &format!("c{i}"),
                    &format!("sess-{i}"),
                    "2026-07-12T11:59:00Z",
                )
            })
            .collect();

        let projection = project_peer_presence(&candidates, now, CLAIM_TTL_SECONDS);
        assert_eq!(projection.board["count"].as_u64().unwrap(), 6);
        assert_eq!(projection.board["items"].as_array().unwrap().len(), 5);
        assert_eq!(projection.board["overflow"].as_u64().unwrap(), 1);
        assert!(projection.expired_during_render.is_empty());

        let envelope = presence_envelope(
            None,
            "2026-07-12T12:00:00Z",
            "2026-07-12T12:00:00Z",
            PresenceOutcome::Read(projection),
        );
        assert_eq!(envelope["snapshot"]["sources"][0]["state"], "ok");
        assert_no_forbidden_keys(&envelope);
    }

    // ── ④ TTL boundary: 1s-left alive, past expiry gone, render-window expiry ─

    #[test]
    fn ttl_boundary_one_second_left_is_alive() {
        // TTL = 1800s; heartbeat 1799s before render → 1s of life left.
        let now = ts("2026-07-12T12:00:00Z");
        let one_second_left = claim("c", "sess", "2026-07-12T11:30:01Z");
        let projection = project_peer_presence(&[one_second_left], now, 1800);
        assert_eq!(projection.board["count"].as_u64().unwrap(), 1);
        assert!(projection.expired_during_render.is_empty());
    }

    #[test]
    fn ttl_render_window_expiry_is_flagged_not_counted_alive() {
        // The candidate was fresh at snapshot time but its heartbeat is now
        // past the TTL horizon at render time (1801s ago, TTL 1800s).
        let now_render = ts("2026-07-12T12:00:00Z");
        let expired = claim("c", "sess", "2026-07-12T11:29:59Z");
        let projection = project_peer_presence(&[expired], now_render, 1800);

        assert_eq!(
            projection.board["count"].as_u64().unwrap(),
            0,
            "an expired-during-render claim must NOT be counted as alive"
        );
        assert_eq!(projection.board["items"].as_array().unwrap().len(), 0);
        assert_eq!(projection.expired_during_render.len(), 1);
        assert_eq!(
            projection.expired_during_render[0]["expired_during_render"], true,
            "the render-window expiry must be explicitly flagged, never presented as live"
        );
        assert!(
            projection.as_of.is_none(),
            "as_of has no alive row to report"
        );
    }

    #[test]
    fn ttl_exact_horizon_is_still_alive_not_off_by_one() {
        // Heartbeat exactly TTL seconds ago: `is_claim_stale` uses `> ttl`, so
        // exactly-at-the-horizon is still alive.
        let now = ts("2026-07-12T12:00:00Z");
        let at_horizon = claim("c", "sess", "2026-07-12T11:30:00Z");
        let projection = project_peer_presence(&[at_horizon], now, 1800);
        assert_eq!(projection.board["count"].as_u64().unwrap(), 1);
        assert!(projection.expired_during_render.is_empty());
    }

    // ── ⑤ noun whitelist: outcomes → denied; storefront never leaks keys ─────

    #[test]
    fn non_presence_noun_is_denied() {
        assert!(PeerNoun::parse("outcomes").is_none());
        assert!(PeerNoun::parse("sticky").is_none());
        assert!(PeerNoun::parse("handoff").is_none());
        assert!(PeerNoun::parse("memories").is_none());
        assert!(matches!(
            PeerNoun::parse("presence"),
            Some(PeerNoun::Presence)
        ));

        let envelope = denied_envelope(
            "outcomes",
            Some("codex"),
            "2026-07-12T00:00:00Z",
            "2026-07-12T00:00:00Z",
        );
        assert_eq!(envelope["status"], "denied");
        assert!(
            !envelope["errors"].as_array().unwrap().is_empty(),
            "a denied noun must carry an explaining error"
        );
        assert_eq!(envelope["errors"][0]["code"], "noun_not_whitelisted");
        // No source was consulted for a denied noun.
        assert!(envelope["snapshot"]["sources"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn storefront_response_never_contains_other_noun_keys() {
        // Denied envelope for a forbidden noun…
        let denied = denied_envelope(
            "outcomes",
            None,
            "2026-07-12T00:00:00Z",
            "2026-07-12T00:00:00Z",
        );
        assert_no_forbidden_keys(&denied);

        // …and a fully-populated presence-ok envelope. Even with a live board,
        // the response key set must never include another noun's payload key.
        let now = ts("2026-07-12T12:00:00Z");
        let projection = project_peer_presence(
            &[claim("c", "sess", "2026-07-12T11:59:00Z")],
            now,
            CLAIM_TTL_SECONDS,
        );
        let ok = presence_envelope(
            Some("sess"),
            "2026-07-12T12:00:00Z",
            "2026-07-12T12:00:00Z",
            PresenceOutcome::Read(projection),
        );
        assert_no_forbidden_keys(&ok);
    }

    // ── target filtering: single-seat narrowing ──────────────────────────────

    #[test]
    fn target_filter_narrows_to_a_single_seat() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("peer.db");
        let db_str = db.to_str().unwrap();
        {
            let store = MemoryStore::open(db_str).unwrap();
            for (id, sess) in [("a", "codex"), ("b", "claude-code")] {
                memcore::insert_claim(
                    store.connection(),
                    &memcore::NewSessionClaim {
                        claim_id: id.to_string(),
                        session_client: Some(sess.to_string()),
                        issue_ref: Some(format!("org/repo#{id}")),
                        flow_id: None,
                        dispatch_id: None,
                        branch: "feat/x".to_string(),
                        declared_file_scope: None,
                        created_at: memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
                    },
                )
                .unwrap();
            }
        }
        let read = PeerPublicationRead::open_at(db_str).unwrap();
        let now = jiff::Timestamp::now();

        let all = read
            .read_presence(None, now, now, CLAIM_TTL_SECONDS)
            .unwrap();
        assert_eq!(all.board["count"].as_u64().unwrap(), 2, "board sees both");

        let one = read
            .read_presence(Some("codex"), now, now, CLAIM_TTL_SECONDS)
            .unwrap();
        assert_eq!(
            one.board["count"].as_u64().unwrap(),
            1,
            "target filter narrows to the single seat"
        );
        assert_eq!(
            one.board["items"][0]["session_client"], "codex",
            "the narrowed row is the requested seat"
        );
    }

    // ── noun=run: target-required, empty vs unavailable, real read ───────────

    /// Build a `MemoryServer` whose global DB lives at
    /// `<tmp>/global/memory.db` — the exact shape `runs_dir_for_server`
    /// special-cases to resolve `<tmp>/runs` as the dispatch run-dir root
    /// (`dispatch_ops::board::paths::runs_dir_for_server`), so a dispatch_id
    /// resolved through this server's claims table can be paired with a real
    /// `runs/<dispatch_id>/status.json` on disk.
    fn run_test_server(tmp: &std::path::Path) -> crate::MemoryServer {
        let global_db = tmp.join("global").join("memory.db");
        crate::MemoryServer::new(global_db, None).expect("test memory server")
    }

    fn bind_run_claim_to_local_identity(
        server: &crate::MemoryServer,
        global_db: &std::path::Path,
        claim_id: &str,
    ) {
        crate::claims_ops::admit_agent_connection(server, Some("agent.codex".to_string()), true)
            .expect("same-host identity admission");
        let store = memcore::MemoryStore::open(global_db.to_str().unwrap()).unwrap();
        store
            .connection()
            .execute(
                "UPDATE session_claims SET agent_identity_id='agent.codex' WHERE claim_id=?1",
                [claim_id],
            )
            .expect("bind claim to identity");
    }

    #[test]
    fn run_noun_without_target_is_target_required_not_noun_not_whitelisted() {
        // Baseline-green preservation test: `run` without a target already
        // returned this specific denial before the A2A callback work. It guards
        // the existing entry-point behavior and is not counted as a RED proof.
        let dir = tempfile::tempdir().unwrap();
        let server = run_test_server(dir.path());
        let body = handle_peer_query(
            &server,
            PeerQueryParams {
                target_session_client: None,
                noun: "run".to_string(),
            },
        )
        .unwrap();
        let envelope: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(envelope["status"], "denied");
        assert_eq!(envelope["errors"][0]["code"], "target_required");
        assert_no_forbidden_keys(&envelope);
    }

    #[test]
    fn run_noun_with_no_active_claim_refuses_unresolved_a2a_recipient() {
        let dir = tempfile::tempdir().unwrap();
        let server = run_test_server(dir.path());
        // No claim seeded at all for "codex".
        let body = handle_peer_query(
            &server,
            PeerQueryParams {
                target_session_client: Some("codex".to_string()),
                noun: "run".to_string(),
            },
        )
        .unwrap();
        let envelope: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(envelope["status"], "unreachable");
        assert_eq!(envelope["errors"][0]["code"], "recipient_unresolved");
        assert!(
            envelope.get("turn_boundary_callback").is_none(),
            "an unresolved recipient must never receive a seat/sticky fallback callback: {envelope}"
        );
        assert_no_forbidden_keys(&envelope);
    }

    /// Break caught: teaching a seat/session callback instead of binding the
    /// response to one active AgentIdentity and one stable publication ref.
    #[test]
    fn run_noun_teaches_only_identity_bound_a2a_callback() {
        let dir = tempfile::tempdir().unwrap();
        let global_db = dir.path().join("global").join("memory.db");
        let server = crate::MemoryServer::new(global_db.clone(), None).expect("server");
        crate::claims_ops::admit_agent_connection(&server, Some("agent.codex".to_string()), true)
            .expect("same-host recipient admission");
        {
            let store = memcore::MemoryStore::open(global_db.to_str().unwrap()).unwrap();
            memcore::insert_claim(
                store.connection(),
                &memcore::NewSessionClaim {
                    claim_id: "claim-a2a-run".to_string(),
                    session_client: Some("codex".to_string()),
                    issue_ref: Some("org/repo#1751".to_string()),
                    flow_id: None,
                    dispatch_id: Some("d-a2a-run".to_string()),
                    branch: "leaf/1751".to_string(),
                    declared_file_scope: None,
                    created_at: memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
                },
            )
            .unwrap();
            store
                .connection()
                .execute(
                    "UPDATE session_claims SET agent_identity_id='agent.codex' WHERE claim_id='claim-a2a-run'",
                    [],
                )
                .unwrap();
        }
        let run_dir = dir.path().join("runs").join("d-a2a-run");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(
            run_dir.join("status.json"),
            serde_json::json!({"dispatch_id":"d-a2a-run"}).to_string(),
        )
        .unwrap();
        std::fs::write(run_dir.join("progress.jsonl"), "").unwrap();

        let query = || {
            let body = handle_peer_query(
                &server,
                PeerQueryParams {
                    target_session_client: Some("codex".to_string()),
                    noun: "run".to_string(),
                },
            )
            .unwrap();
            serde_json::from_str::<serde_json::Value>(&body).unwrap()
        };
        let first = query();
        let second = query();
        let callback = &first["turn_boundary_callback"];
        assert_eq!(callback["mechanism"], "tachi_a2a");
        assert_eq!(callback["action"], "respond");
        assert_eq!(callback["recipient_agent_identity_id"], "agent.codex");
        assert!(callback["subject_ref"]
            .as_str()
            .is_some_and(|value| value.starts_with("peer_publication:")));
        assert_eq!(
            first["peer_publication_id"], second["peer_publication_id"],
            "the same target/noun/identity must retain one stable publication ref"
        );
        let serialized = callback.to_string();
        assert!(!serialized.contains("sticky"), "{serialized}");
        assert!(!serialized.contains("seat"), "{serialized}");
    }

    /// Break caught: arbitrarily choosing one identity when a session-client
    /// target currently maps to conflicting live AgentIdentity rows.
    #[test]
    fn run_noun_refuses_conflicting_current_identity_mapping() {
        let dir = tempfile::tempdir().unwrap();
        let global_db = dir.path().join("global").join("memory.db");
        let server = crate::MemoryServer::new(global_db.clone(), None).expect("server");
        for identity in ["agent.one", "agent.two"] {
            crate::claims_ops::admit_agent_connection(&server, Some(identity.to_string()), true)
                .expect("same-host admission");
        }
        {
            let store = memcore::MemoryStore::open(global_db.to_str().unwrap()).unwrap();
            for (index, identity) in ["agent.one", "agent.two"].into_iter().enumerate() {
                let claim_id = format!("claim-conflict-{index}");
                memcore::insert_claim(
                    store.connection(),
                    &memcore::NewSessionClaim {
                        claim_id: claim_id.clone(),
                        session_client: Some("codex".to_string()),
                        issue_ref: Some(format!("org/repo#{}", 1751 + index)),
                        flow_id: None,
                        dispatch_id: Some(format!("d-conflict-{index}")),
                        branch: "leaf/1751".to_string(),
                        declared_file_scope: None,
                        created_at: memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
                    },
                )
                .unwrap();
                store
                    .connection()
                    .execute(
                        "UPDATE session_claims SET agent_identity_id=?1 WHERE claim_id=?2",
                        rusqlite::params![identity, claim_id],
                    )
                    .unwrap();
            }
        }

        let body = handle_peer_query(
            &server,
            PeerQueryParams {
                target_session_client: Some("codex".to_string()),
                noun: "run".to_string(),
            },
        )
        .unwrap();
        let envelope: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(envelope["status"], "unreachable");
        assert_eq!(envelope["errors"][0]["code"], "recipient_unresolved");
        assert!(envelope.get("turn_boundary_callback").is_none());
    }

    /// Break caught: historical local admission is enough for a direct A2A
    /// response, but it must not keep an automatic peer callback alive after
    /// the recipient's newer, current admission becomes unavailable.
    #[test]
    fn run_noun_requires_current_local_admission_for_callback() {
        let dir = tempfile::tempdir().unwrap();
        let global_db = dir.path().join("global").join("memory.db");
        let server = crate::MemoryServer::new(global_db.clone(), None).expect("server");

        memcore::insert_claim(
            memcore::MemoryStore::open(global_db.to_str().unwrap())
                .unwrap()
                .connection(),
            &memcore::NewSessionClaim {
                claim_id: "claim-current-admission".to_string(),
                session_client: Some("codex".to_string()),
                issue_ref: Some("org/repo#1751".to_string()),
                flow_id: None,
                dispatch_id: None,
                branch: "leaf/1751".to_string(),
                declared_file_scope: None,
                created_at: memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
            },
        )
        .unwrap();
        bind_run_claim_to_local_identity(&server, &global_db, "claim-current-admission");

        let store = memcore::MemoryStore::open(global_db.to_str().unwrap()).unwrap();
        memcore::record_unverified_admission(
            store.connection(),
            "admission-current-unavailable",
            "agent.codex",
            "connection-current-unavailable",
            memcore::UnverifiedAdmissionState::Unavailable,
        )
        .unwrap();
        store
            .connection()
            .execute(
                "UPDATE identity_admissions SET created_at='2098-08-13T00:00:00.000Z' WHERE admission_id='admission-current-unavailable'",
                [],
            )
            .unwrap();

        let query = || {
            let body = handle_peer_query(
                &server,
                PeerQueryParams {
                    target_session_client: Some("codex".to_string()),
                    noun: "run".to_string(),
                },
            )
            .unwrap();
            serde_json::from_str::<serde_json::Value>(&body).unwrap()
        };
        let unavailable = query();
        assert_eq!(unavailable["status"], "unreachable");
        assert_eq!(unavailable["errors"][0]["code"], "recipient_unresolved");
        assert!(
            unavailable.get("turn_boundary_callback").is_none(),
            "a later unavailable admission must suppress the automatic callback: {unavailable}"
        );

        memcore::record_unverified_admission(
            store.connection(),
            "admission-current-recovered",
            "agent.codex",
            "connection-current-recovered",
            memcore::UnverifiedAdmissionState::SelfAsserted,
        )
        .unwrap();
        store
            .connection()
            .execute(
                "UPDATE identity_admissions SET created_at='2099-08-13T00:00:00.000Z' WHERE admission_id='admission-current-recovered'",
                [],
            )
            .unwrap();

        let recovered = query();
        assert_eq!(recovered["status"], "ok");
        assert_eq!(
            recovered["turn_boundary_callback"]["recipient_agent_identity_id"],
            "agent.codex"
        );
        assert_eq!(recovered["recipient_identity_assurance"], "self_asserted");
    }

    #[test]
    fn run_noun_resolves_dispatch_id_and_reads_status_and_progress_tail() {
        let dir = tempfile::tempdir().unwrap();
        let global_db = dir.path().join("global").join("memory.db");
        let server = crate::MemoryServer::new(global_db.clone(), None).expect("server");

        // Seed an active claim carrying a dispatch_id for "codex".
        {
            let store = memcore::MemoryStore::open(global_db.to_str().unwrap()).unwrap();
            memcore::insert_claim(
                store.connection(),
                &memcore::NewSessionClaim {
                    claim_id: "claim-run-1".to_string(),
                    session_client: Some("codex".to_string()),
                    issue_ref: Some("org/repo#1".to_string()),
                    flow_id: None,
                    dispatch_id: Some("d-run-123".to_string()),
                    branch: "feat/x".to_string(),
                    declared_file_scope: None,
                    created_at: memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
                },
            )
            .unwrap();
        }
        bind_run_claim_to_local_identity(&server, &global_db, "claim-run-1");

        // Write a real run-dir: <tmp>/runs/d-run-123/{status.json,progress.jsonl}
        let run_dir = dir.path().join("runs").join("d-run-123");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(
            run_dir.join("status.json"),
            serde_json::json!({
                "dispatch_id": "d-run-123",
                "task": "fix the thing",
                "agent": "codex",
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            run_dir.join("progress.jsonl"),
            "{\"event\":\"a\",\"timestamp\":\"t1\"}\n\
             {\"event\":\"b\",\"timestamp\":\"t2\"}\n\
             {\"event\":\"c\",\"timestamp\":\"t3\"}\n",
        )
        .unwrap();

        let body = handle_peer_query(
            &server,
            PeerQueryParams {
                target_session_client: Some("codex".to_string()),
                noun: "run".to_string(),
            },
        )
        .unwrap();
        let envelope: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(envelope["status"], "ok", "envelope: {envelope}");
        assert_eq!(envelope["result"]["dispatch_id"], "d-run-123");
        assert_eq!(
            envelope["result"]["status"]["dispatch_id"], "d-run-123",
            "run_status projection must carry through: {envelope}"
        );
        let events = envelope["result"]["recent_events"].as_array().unwrap();
        assert_eq!(
            events.len(),
            3,
            "all three progress lines fit under the cap"
        );
        assert_eq!(events[0]["event"], "a");
        assert_eq!(events[2]["event"], "c");
        assert_no_forbidden_keys(&envelope);
    }

    #[test]
    fn run_noun_missing_run_dir_is_unreachable_for_run_status_source() {
        let dir = tempfile::tempdir().unwrap();
        let global_db = dir.path().join("global").join("memory.db");
        let server = crate::MemoryServer::new(global_db.clone(), None).expect("server");
        {
            let store = memcore::MemoryStore::open(global_db.to_str().unwrap()).unwrap();
            memcore::insert_claim(
                store.connection(),
                &memcore::NewSessionClaim {
                    claim_id: "claim-run-2".to_string(),
                    session_client: Some("codex".to_string()),
                    issue_ref: Some("org/repo#2".to_string()),
                    flow_id: None,
                    dispatch_id: Some("d-missing-456".to_string()),
                    branch: "feat/y".to_string(),
                    declared_file_scope: None,
                    created_at: memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
                },
            )
            .unwrap();
        }
        bind_run_claim_to_local_identity(&server, &global_db, "claim-run-2");
        // No run_dir written on disk for d-missing-456.

        let body = handle_peer_query(
            &server,
            PeerQueryParams {
                target_session_client: Some("codex".to_string()),
                noun: "run".to_string(),
            },
        )
        .unwrap();
        let envelope: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(envelope["status"], "unreachable", "envelope: {envelope}");
        let sources = envelope["snapshot"]["sources"].as_array().unwrap();
        let run_status_source = sources
            .iter()
            .find(|s| s["name"] == "run_status")
            .expect("run_status source listed");
        assert_eq!(run_status_source["state"], "unavailable");
        assert!(
            !envelope["errors"].as_array().unwrap().is_empty(),
            "an unreadable run_status source must carry an explaining error: {envelope}"
        );
        assert_no_forbidden_keys(&envelope);
    }

    // ── fix-round (codex `codex-e0a3c` finding D): the tail must never leak
    // raw ACP message/thinking text or subprocess output through as a
    // "recent event" ──────────────────────────────────────────────────────

    #[test]
    fn run_noun_progress_tail_strips_raw_text_and_backend_metadata() {
        // RED before this fix-round's `project_progress_event` allowlist:
        // `read_recent_progress_events` used to pass every parsed JSON
        // object through verbatim, so a line shaped like a real
        // `acp_native_message`/`acpx_message`/`subprocess_finished` write
        // (raw agent text under `text`/`output_tail`, plus vendor metadata
        // like `acp_event`/`agent`/`tachi_target`) would have reached the
        // peer-publication envelope unfiltered. GREEN after: only
        // `event`/`timestamp`/`status`/`dispatch_id` survive the tail.
        const SECRET_TEXT: &str = "reasoning-about-the-vault-passphrase-do-not-leak-this";

        let dir = tempfile::tempdir().unwrap();
        let global_db = dir.path().join("global").join("memory.db");
        let server = crate::MemoryServer::new(global_db.clone(), None).expect("server");
        {
            let store = memcore::MemoryStore::open(global_db.to_str().unwrap()).unwrap();
            memcore::insert_claim(
                store.connection(),
                &memcore::NewSessionClaim {
                    claim_id: "claim-run-3".to_string(),
                    session_client: Some("codex".to_string()),
                    issue_ref: Some("org/repo#3".to_string()),
                    flow_id: None,
                    dispatch_id: Some("d-run-789".to_string()),
                    branch: "feat/z".to_string(),
                    declared_file_scope: None,
                    created_at: memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
                },
            )
            .unwrap();
        }
        bind_run_claim_to_local_identity(&server, &global_db, "claim-run-3");

        let run_dir = dir.path().join("runs").join("d-run-789");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(
            run_dir.join("status.json"),
            serde_json::json!({ "dispatch_id": "d-run-789", "agent": "codex" }).to_string(),
        )
        .unwrap();
        // A real `acp_native_message`-shaped line (see `connection.rs`'s
        // `append_mapped_event`) plus a `subprocess_finished`-shaped line
        // (see `execution.rs`) — both real writers that append raw content
        // to THIS file, not a synthetic worst case.
        let acp_message_line = serde_json::json!({
            "event": "acp_native_message",
            "dispatch_id": "d-run-789",
            "agent": "codex",
            "acp_event": "session/update",
            "text": SECRET_TEXT,
            "status": "ok",
            "timestamp": "t1",
        });
        let subprocess_line = serde_json::json!({
            "event": "subprocess_finished",
            "dispatch_id": "d-run-789",
            "agent": "codex",
            "exit_code": 0,
            "output_tail": SECRET_TEXT,
            "timestamp": "t2",
        });
        std::fs::write(
            run_dir.join("progress.jsonl"),
            format!("{}\n{}\n", acp_message_line, subprocess_line),
        )
        .unwrap();

        let body = handle_peer_query(
            &server,
            PeerQueryParams {
                target_session_client: Some("codex".to_string()),
                noun: "run".to_string(),
            },
        )
        .unwrap();

        assert!(
            !body.contains(SECRET_TEXT),
            "peer_query run tail leaked raw progress content into the envelope: {body}"
        );

        let envelope: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(envelope["status"], "ok", "envelope: {envelope}");
        let events = envelope["result"]["recent_events"].as_array().unwrap();
        assert_eq!(events.len(), 2, "both lines survive the tail: {envelope}");
        for event in events {
            let obj = event.as_object().expect("projected event is an object");
            for key in obj.keys() {
                assert!(
                    PROGRESS_EVENT_PROJECTION_KEYS.contains(&key.as_str()),
                    "progress tail leaked a non-allowlisted key '{key}': {envelope}"
                );
            }
        }
        assert_eq!(events[0]["event"], "acp_native_message");
        assert_eq!(events[0]["dispatch_id"], "d-run-789");
        assert_eq!(events[1]["event"], "subprocess_finished");
        assert_no_forbidden_keys(&envelope);
    }

    #[test]
    fn run_noun_progress_tail_logs_and_skips_malformed_line_without_faking_empty() {
        // A single malformed line surrounded by valid ones must be dropped
        // from the tail (never surfaced as a fabricated event) while the
        // valid neighbors still come through — malformed-but-not-alone must
        // not collapse the whole tail to `empty`.
        let dir = tempfile::tempdir().unwrap();
        let global_db = dir.path().join("global").join("memory.db");
        let server = crate::MemoryServer::new(global_db.clone(), None).expect("server");
        {
            let store = memcore::MemoryStore::open(global_db.to_str().unwrap()).unwrap();
            memcore::insert_claim(
                store.connection(),
                &memcore::NewSessionClaim {
                    claim_id: "claim-run-4".to_string(),
                    session_client: Some("codex".to_string()),
                    issue_ref: Some("org/repo#4".to_string()),
                    flow_id: None,
                    dispatch_id: Some("d-run-999".to_string()),
                    branch: "feat/w".to_string(),
                    declared_file_scope: None,
                    created_at: memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
                },
            )
            .unwrap();
        }
        bind_run_claim_to_local_identity(&server, &global_db, "claim-run-4");
        let run_dir = dir.path().join("runs").join("d-run-999");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(
            run_dir.join("status.json"),
            serde_json::json!({ "dispatch_id": "d-run-999" }).to_string(),
        )
        .unwrap();
        std::fs::write(
            run_dir.join("progress.jsonl"),
            "{\"event\":\"a\",\"timestamp\":\"t1\"}\n\
             not-json-at-all\n\
             {\"event\":\"b\",\"timestamp\":\"t2\"}\n",
        )
        .unwrap();

        let body = handle_peer_query(
            &server,
            PeerQueryParams {
                target_session_client: Some("codex".to_string()),
                noun: "run".to_string(),
            },
        )
        .unwrap();
        let envelope: serde_json::Value = serde_json::from_str(&body).unwrap();
        let events = envelope["result"]["recent_events"].as_array().unwrap();
        assert_eq!(
            events.len(),
            2,
            "the malformed line is skipped, not fabricated into the tail: {envelope}"
        );
        assert_eq!(events[0]["event"], "a");
        assert_eq!(events[1]["event"], "b");
    }

    #[test]
    fn checkpoint_and_events_nouns_remain_denied() {
        // NOTE: this is a regression guard for the deliberate #1016 leaf gap
        // (module doc), not a discriminating test for THIS PR — `checkpoint`
        // and `events` were never routable on origin/main either (S1's
        // whitelist was `presence`-only), so this assertion is baseline-green
        // before and after this leaf. It stays because it pins the intended
        // invariant (both hit a project-routing / missing-correlator wall on
        // inspection and are NOT routed rather than guessed), not because it
        // proves anything new landed here.
        assert!(PeerNoun::parse("checkpoint").is_none());
        assert!(PeerNoun::parse("events").is_none());
        assert!(PeerNoun::parse("event_ledger").is_none());
    }
    #[test]
    fn canonical_rows_never_enter_peer_presence_or_target_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let server = run_test_server(dir.path());
        crate::claims_ops::admit_agent_connection(&server, Some("public.agent".into()), true)
            .unwrap();
        let db = server.global_db_path_buf();
        let store = MemoryStore::open(db.to_str().unwrap()).unwrap();
        memcore::insert_claim(
            store.connection(),
            &memcore::NewSessionClaim {
                claim_id: "public".into(),
                session_client: Some("public-seat".into()),
                issue_ref: Some("org/repo#1".into()),
                created_at: memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
                ..Default::default()
            },
        )
        .unwrap();
        store.connection().execute("UPDATE session_claims SET agent_identity_id='public.agent' WHERE claim_id='public'", []).unwrap();
        let read = PeerPublicationRead::open_at(db.to_str().unwrap()).unwrap();
        let now = jiff::Timestamp::now();
        let before = read.read_presence(None, now, now, 1800).unwrap();
        let missing = read
            .resolve_active_peer_target("hidden-seat", now, 1800)
            .unwrap_err();
        for n in 0..65 {
            let id = format!("private-{n}");
            memcore::insert_claim(
                store.connection(),
                &memcore::NewSessionClaim {
                    claim_id: id.clone(),
                    session_client: Some(if n == 0 { "public-seat" } else { "hidden-seat" }.into()),
                    issue_ref: Some("private/repo#123".into()),
                    flow_id: Some("flow_private".into()),
                    created_at: memcore::time_compat::rfc3339_compat(
                        now + jiff::SignedDuration::from_secs(5),
                    ),
                    ..Default::default()
                },
            )
            .unwrap();
            store.connection().execute("UPDATE session_claims SET canonical_project='private', mode='invalid-private-sentinel' WHERE claim_id=?1", [&id]).unwrap();
        }
        let after = read.read_presence(None, now, now, 1800).unwrap();
        assert_eq!(after.board, before.board);
        assert_eq!(after.as_of, before.as_of);
        assert_eq!(after.expired_during_render, before.expired_during_render);
        assert_eq!(
            read.resolve_active_peer_target("hidden-seat", now, 1800)
                .unwrap_err(),
            missing
        );
        assert!(read
            .resolve_active_peer_target("public-seat", now, 1800)
            .is_ok());
        let body = handle_peer_query(
            &server,
            PeerQueryParams {
                target_session_client: None,
                noun: "presence".into(),
            },
        )
        .unwrap();
        assert!(!body.contains("private/repo"));
        assert!(!body.contains("flow_private"));
        assert!(!body.contains("hidden-seat"));
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_no_forbidden_keys(&value);
    }
}
