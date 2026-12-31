//! Streamable-HTTP `--daemon` transport for portable-server (tachi #938).
//!
//! Mirrors the full tachi-server daemon's streamable-HTTP shape
//! (`crates/tachi-server/src/bootstrap/serve/daemon.rs`) at portable scale:
//! same `rmcp::transport::streamable_http_server` + axum `.nest_service`
//! pattern, same `/health` route, same 127.0.0.1-only bind, same tool
//! surface as stdio mode (one [`PortableServer`] service object, two
//! transports). Dropped at portable scale because this crate has no
//! `tachi-server` dependency by construction (see `service.rs`'s module
//! doc): the PR-4 singleton daemon lock, foundry/manifest schedulers, idle
//! reaper, and pid discovery file. This is a plain transport swap, not a
//! daemon-lifecycle port.
//!
//! Fail-loud posture (#936 lesson, floor version — see [`watchdog`]): axum
//! 0.7's `serve` loop retries every accept-level error internally and can
//! never itself signal "the listener died", so a self-probe [`watchdog`]
//! task provides the actual liveness signal, and both shutdown-signal
//! branches (SIGINT/SIGTERM) treat their own handler-installation failure
//! as fatal rather than silently reporting a clean exit.

use std::sync::Arc;
use std::time::Duration;

use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};

use crate::malformed_json_middleware::normalize_malformed_mcp_json_response;
use crate::service::PortableServer;

/// How often the liveness watchdog (see [`watchdog`]) self-probes.
const LIVENESS_PROBE_INTERVAL: Duration = Duration::from_secs(30);
/// Consecutive failed self-probes before the watchdog gives up and fires.
const LIVENESS_FAILURE_LIMIT: u32 = 3;

/// Bind loopback-only and serve `server`'s tool surface over streamable HTTP
/// at `/mcp`, plus a `/health` probe at `/health`.
///
/// Loopback (`127.0.0.1`) is hard-coded — there is deliberately no `--bind`
/// flag. This profile's auth posture is loopback-trust (mirroring the full
/// daemon's #732 posture): no bearer-token or ACL layer exists here, so
/// accepting a bind target on anything other than loopback would silently
/// turn "resident on this machine" into "reachable from the network" with
/// no explicit opt-in step from the operator.
///
/// Returns `Ok(())` only on a commanded shutdown (SIGINT/SIGTERM, with the
/// signal handler itself successfully installed). Anything else — a bind
/// I/O error, a signal-handler *installation* failure, or the [`watchdog`]
/// giving up after repeated failed self-probes because the listener has
/// gone quietly dead — is reported as `Err` so the caller fails loud
/// instead of lingering deaf (the #936 lesson).
pub async fn serve_http(
    server: PortableServer,
    port: u16,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (listener, local_addr) = bind_loopback(port).await?;
    eprintln!("[portable-server] daemon listening on http://{local_addr}");
    run(listener, server).await
}

/// Bind the loopback listener and report the actual local address (`--port
/// 0` resolves to an OS-assigned ephemeral port — used by tests).
async fn bind_loopback(
    port: u16,
) -> std::io::Result<(tokio::net::TcpListener, std::net::SocketAddr)> {
    let bind_addr = format!("127.0.0.1:{port}");
    let listener = tokio::net::TcpListener::bind(&bind_addr).await?;
    let local_addr = listener.local_addr()?;
    Ok((listener, local_addr))
}

/// Build the axum router (`/health` + `/mcp`) and serve it on `listener`
/// until a shutdown signal arrives, a signal handler fails to install, or
/// the [`watchdog`] gives up on a quietly-dead listener.
async fn run(
    listener: tokio::net::TcpListener,
    server: PortableServer,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // A loopback MCP session is not an authenticated per-kind writer. Drop
    // any grant supplied by a programmatic host before creating HTTP sessions.
    let server = server.without_typed_writer();
    let local_addr = listener.local_addr()?;
    let health_server = server.clone();
    let http_config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(true)
        .with_stateless_protocol_metadata_required(true)
        // No browser origin is registered; clients that send no `Origin`
        // (CLI, MCP hosts) are unaffected.
        .enforce_origin_validation();

    let mcp_service = StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(LocalSessionManager::default()),
        http_config,
    );

    let router = axum::Router::new()
        .route(
            "/health",
            axum::routing::get(move || {
                let health_server = health_server.clone();
                async move {
                    // Audit B6: the store probe waits on the store mutexes on
                    // the blocking pool, never on an executor worker.
                    let db_ok = health_server.health_ok_off_executor().await;
                    let code = if db_ok {
                        axum::http::StatusCode::OK
                    } else {
                        axum::http::StatusCode::SERVICE_UNAVAILABLE
                    };
                    (code, axum::Json(health_payload(db_ok)))
                }
            }),
        )
        .nest_service("/mcp", mcp_service)
        .layer(axum::middleware::from_fn(
            normalize_malformed_mcp_json_response,
        ))
        // Outermost: runs before every route, including `/health` and `/mcp`.
        .layer(axum::middleware::from_fn(require_loopback_host));

    // No `with_graceful_shutdown`/cancellation-token wiring: `tokio::select!`
    // drops whichever branch didn't resolve, so the signal branches below
    // are already "stop serving now" — the extra machinery the full daemon
    // carries (idle reaper, singleton lock, manifest scheduler) doesn't
    // apply at portable scale (see module doc).
    let watchdog_addr = local_addr;
    tokio::select! {
        // TRUTH (not aspiration): axum 0.7's `Serve::into_future` is an
        // unconditional `loop { tcp_accept(..).await; .. }` with no `break` —
        // `tcp_accept` itself swallows every accept error (`error!` + 1s
        // sleep + retry, see axum-0.7.9 `src/serve.rs:474-498`) and never
        // returns one to the caller. In practice this arm cannot fire: a
        // dead/EBADF listener still loops forever inside axum, silently, and
        // this branch would never see it. Kept as defense-in-depth against
        // axum changing that behavior upstream — the [`watchdog`] arm below
        // is what actually catches "the listener went quietly dead" today.
        result = axum::serve(listener, router) => {
            match result {
                Ok(()) => Err("HTTP server exited unexpectedly (no shutdown signal received)".into()),
                Err(e) => Err(format!("HTTP server failed: {e}").into()),
            }
        }
        result = tokio::signal::ctrl_c() => {
            match result {
                Ok(()) => {
                    eprintln!("[portable-server] SIGINT — shutting down");
                    Ok(())
                }
                Err(e) => Err(format!("failed to install SIGINT handler: {e}").into()),
            }
        }
        result = sigterm() => {
            match result {
                Ok(()) => {
                    eprintln!("[portable-server] SIGTERM — shutting down");
                    Ok(())
                }
                Err(e) => Err(format!("failed to install SIGTERM handler: {e}").into()),
            }
        }
        () = watchdog(move || {
            let addr = watchdog_addr;
            async move {
                tokio::time::timeout(Duration::from_secs(5), tokio::net::TcpStream::connect(addr))
                    .await
                    .map(|r| r.is_ok())
                    .unwrap_or(false)
            }
        }) => {
            Err("liveness watchdog: listener unresponsive after repeated self-probes".into())
        }
    }
}

/// Self-liveness probe (#938, mirroring the full daemon's #936 watchdog
/// posture at portable scale, floor version — TODO(#938): the full daemon's
/// watchdog probes its real `/health` endpoint over HTTP; this probes with a
/// raw TCP connect instead, to avoid pulling an HTTP client into the
/// runtime — a real `/health` GET can be swapped in without changing this
/// function's shape if that gap ever matters).
///
/// axum 0.7's serve loop can never itself signal "the listener died" (see
/// `run`'s comment on the `axum::serve` select arm), so this task
/// periodically calls `probe` and, after [`LIVENESS_FAILURE_LIMIT`]
/// consecutive failures, resolves so `run` can fail loud instead of the
/// process sitting on a dead listener forever. A single success resets the
/// streak. `probe` is injected so tests can drive the failure/success
/// sequence without a real dead socket or 90s of wall-clock sleep.
async fn watchdog<F, Fut>(mut probe: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let mut consecutive_failures = 0u32;
    loop {
        tokio::time::sleep(LIVENESS_PROBE_INTERVAL).await;
        if probe().await {
            consecutive_failures = 0;
            continue;
        }
        consecutive_failures += 1;
        eprintln!(
            "[portable-server] liveness probe failed ({consecutive_failures}/{LIVENESS_FAILURE_LIMIT})"
        );
        if consecutive_failures >= LIVENESS_FAILURE_LIMIT {
            return;
        }
    }
}

fn is_valid_host_port(port: &str) -> bool {
    !port.is_empty()
        && port.bytes().all(|byte| byte.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}

/// Whether a `Host` header names the loopback daemon: `localhost`, `127.0.0.1`,
/// or `[::1]`, each with an optional valid `u16` port.
fn is_loopback_host(value: &str) -> bool {
    let value = value.trim();
    if let Some(bracketed) = value.strip_prefix('[') {
        let Some((name, rest)) = bracketed.split_once(']') else {
            return false;
        };
        if name != "::1" {
            return false;
        }
        return rest.is_empty() || rest.strip_prefix(':').is_some_and(is_valid_host_port);
    }
    let (name, port) = match value.rsplit_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (value, None),
    };
    port.is_none_or(is_valid_host_port)
        && (name.eq_ignore_ascii_case("localhost") || name == "127.0.0.1")
}

/// Rejects requests whose `Host` header does not name the loopback daemon.
async fn require_loopback_host(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let named_loopback = request
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .is_some_and(is_loopback_host);
    if !named_loopback {
        // The rejected value is attacker-chosen text and is not logged.
        eprintln!("[portable-server] rejected request whose Host is not the loopback daemon");
        return axum::response::IntoResponse::into_response((
            axum::http::StatusCode::FORBIDDEN,
            axum::Json(serde_json::json!({ "error": "Host header is not allowed" })),
        ));
    }
    next.run(request).await
}

/// `/health` JSON body. Auth posture v1 is loopback-trust (see [`serve_http`]
/// doc) — advertised explicitly so a client hitting this from off-box (via an
/// operator-added reverse proxy/tunnel, since this crate offers no `--bind`
/// escape hatch) can tell the posture was never multi-user-safe by design.
fn health_payload(db_ok: bool) -> serde_json::Value {
    serde_json::json!({
        "status": if db_ok { "ok" } else { "degraded" },
        "profile": "portable",
        "version": env!("CARGO_PKG_VERSION"),
        "git_sha": env!("GIT_SHA"),
        "build_time": env!("BUILD_TIME"),
        "transport": "http",
        "mcp": "streamable-http",
        "bind": "127.0.0.1",
        "auth_posture": "loopback-trust-v1",
        "db_ready": db_ok,
    })
}

/// Resolves `Ok(())` on SIGTERM (Unix only), or `Err` immediately if the
/// handler itself fails to install — mirrors `tokio::signal::ctrl_c()`'s
/// shape so `run`'s select arm can tell "received the signal" apart from
/// "could never listen for it" instead of collapsing both into a silent
/// clean-shutdown report. Never resolves on non-Unix hosts, so the
/// `tokio::select!` branch that awaits this one simply never fires there.
async fn sigterm() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut s = signal(SignalKind::terminate())?;
        s.recv().await;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::future::pending::<std::io::Result<()>>().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use portable_kernel::MemoryStore;

    fn boot() -> PortableServer {
        let store = MemoryStore::open_in_memory().expect("open_in_memory");
        PortableServer::new(
            store,
            Vec::new(),
            None,
            "default".to_string(),
            ":memory:".to_string(),
        )
    }

    /// Install the rustls `ring` crypto provider as the process default —
    /// see the `rustls` line in `Cargo.toml`'s `[dev-dependencies]` for why
    /// this is needed at all (mirrors `tachi-llm::install_tls_provider`).
    /// Idempotent: safe to call from every test in this module.
    fn install_tls_provider() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let _ = rustls::crypto::ring::default_provider().install_default();
        });
    }

    /// Virtual-time proof of [`watchdog`]'s firing rule: it must fire only
    /// after `LIVENESS_FAILURE_LIMIT` *consecutive* probe failures, and a
    /// single success mid-streak must reset the counter rather than merely
    /// delaying the fire. `start_paused` fast-forwards the real 30s/probe
    /// interval so this runs in milliseconds instead of ~90s+.
    #[tokio::test(start_paused = true)]
    async fn watchdog_fires_only_after_consecutive_failures_and_success_resets_streak() {
        use std::sync::atomic::{AtomicU32, Ordering};

        let calls = Arc::new(AtomicU32::new(0));
        let calls_probe = calls.clone();
        // Fail LIVENESS_FAILURE_LIMIT - 1 times, succeed once (must reset the
        // streak), then fail forever — so firing proves the reset happened;
        // firing at exactly LIVENESS_FAILURE_LIMIT calls would mean the
        // single success never reset anything.
        let reset_at = LIVENESS_FAILURE_LIMIT - 1;
        let fire = tokio::time::timeout(
            Duration::from_secs(3600),
            watchdog(move || {
                let n = calls_probe.fetch_add(1, Ordering::SeqCst);
                async move { n == reset_at }
            }),
        )
        .await;

        assert!(
            fire.is_ok(),
            "watchdog must eventually fire, not hang forever"
        );
        // Deterministic sequence: (LIMIT-1) fails, 1 success (resets), then
        // exactly LIMIT fails to fire — 2*LIMIT probes total. If the
        // success hadn't reset the streak, it would've fired after LIMIT
        // probes instead (never reaching the success call at all).
        let total_calls = calls.load(Ordering::SeqCst);
        assert_eq!(
            total_calls,
            2 * LIVENESS_FAILURE_LIMIT,
            "a mid-streak success must reset the failure counter to exactly \
             restart the count, not just delay firing"
        );
    }

    #[test]
    fn health_payload_advertises_loopback_trust() {
        let ok = health_payload(true);
        assert_eq!(ok["status"], "ok");
        assert_eq!(ok["git_sha"], env!("GIT_SHA"));
        assert_eq!(ok["build_time"], env!("BUILD_TIME"));
        assert_eq!(ok["profile"], "portable");
        assert_eq!(ok["transport"], "http");
        assert_eq!(ok["mcp"], "streamable-http");
        assert_eq!(ok["bind"], "127.0.0.1");
        assert_eq!(ok["auth_posture"], "loopback-trust-v1");
        assert_eq!(ok["db_ready"], true);

        let degraded = health_payload(false);
        assert_eq!(degraded["status"], "degraded");
        assert_eq!(degraded["db_ready"], false);
    }

    fn jsonrpc_response(text: &str, id: i64) -> serde_json::Value {
        if let Ok(body) = serde_json::from_str::<serde_json::Value>(text) {
            assert_eq!(body["id"], id, "unexpected response id: {body}");
            return body;
        }
        // SSE may start with an empty priming event. Decode every nonempty
        // data frame, then select the requested JSON-RPC response by id.
        let frames: Vec<serde_json::Value> = text
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
            .filter(|data| !data.is_empty())
            .map(|data| serde_json::from_str(data).expect("SSE JSON-RPC data"))
            .filter(|body: &serde_json::Value| body["id"] == id)
            .collect();
        assert_eq!(
            frames.len(),
            1,
            "expected one response for id {id}: {text:?}"
        );
        frames.into_iter().next().expect("matched response")
    }

    #[tokio::test]
    async fn http_removes_a_host_bound_typed_writer_before_serving_sessions() {
        use crate::service::SaveParams;
        use rmcp::handler::server::wrapper::Parameters;
        use rmcp::model::{CallToolRequestParams, ClientConfig, ProtocolVersion};
        use rmcp::transport::streamable_http_client::{
            StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
        };
        use rmcp::ServiceExt;
        use serde_json::json;

        let dir = crate::typed_startup_tests::TestDir::new();
        let mut config = crate::config::Config::parse(Vec::<String>::new(), |_| None).unwrap();
        config.db_path = dir.path().join("typed.db").to_string_lossy().into_owned();
        config.typed_records =
            Some(serde_json::from_value(crate::config::typed_fixture_value()).unwrap());
        let server = crate::build_server(config).unwrap();
        let mut record = json!({
            "id":"pref-1", "kind":{"name":"user.preference","version":1},
            "keys":{"id":"preference-1","revision":"1"},
            "payload":{"text":"Use concise explanations."}, "links":[]
        });
        let params: SaveParams = serde_json::from_value(json!({"typed_record":record})).unwrap();
        server.save(Parameters(params)).await.unwrap();
        let (listener, address) = bind_loopback(0).await.unwrap();
        let task = tokio::spawn(run(listener, server));
        install_tls_provider();
        let client = ClientConfig::default()
            .with_protocol_version(ProtocolVersion::V_2025_11_25)
            .serve(StreamableHttpClientTransport::from_config(
                StreamableHttpClientTransportConfig::with_uri(format!("http://{address}/mcp")),
            ))
            .await
            .unwrap();
        record["id"] = json!("http-forbidden");
        record["keys"]["revision"] = json!("2");
        for name in [
            "save",
            "hapi_save",
            "tachi_save",
            "hapi_memory",
            "tachi_memory",
        ] {
            let mut args = json!({"typed_record":record,"writer":"private-stdio-host"});
            if name.ends_with("_memory") {
                args["action"] = json!("save");
            }
            let result = client
                .call_tool(
                    CallToolRequestParams::new(name)
                        .with_arguments(args.as_object().unwrap().clone()),
                )
                .await
                .unwrap();
            assert_eq!(result.is_error, Some(true), "{name}: {result:?}");
            assert!(result
                .content
                .iter()
                .filter_map(|content| content.as_text())
                .any(|text| text.text.contains("HTTP typed writes are disabled")));
        }
        for (id, exists) in [("pref-1", true), ("http-forbidden", false)] {
            let args = json!({"id":id,"typed":true});
            let result = client
                .call_tool(
                    CallToolRequestParams::new("get")
                        .with_arguments(args.as_object().unwrap().clone()),
                )
                .await
                .unwrap();
            assert_ne!(result.is_error, Some(true));
            let text = &result
                .content
                .iter()
                .find_map(|content| content.as_text())
                .unwrap()
                .text;
            let value: serde_json::Value = serde_json::from_str(text).unwrap();
            assert_eq!(!value.is_null(), exists);
        }
        client.cancel().await.unwrap();
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn modern_protocol_is_rejected_by_portable_http_adapter() {
        install_tls_provider();
        let (listener, local_addr) = bind_loopback(0).await.expect("bind ephemeral port");
        let task = tokio::spawn(run(listener, boot()));
        let client = reqwest::Client::new();

        let modern_initialize = client
            .post(format!("http://{local_addr}/mcp"))
            .header("mcp-protocol-version", "2026-07-28")
            .header(
                reqwest::header::ACCEPT,
                "application/json, text/event-stream",
            )
            .json(&serde_json::json!({
                "jsonrpc":"2.0", "id":2, "method":"initialize", "params":{
                    "protocolVersion":"2026-07-28", "capabilities":{},
                    "clientInfo":{"name":"incapable-peer-probe", "version":"1"}
                }
            }))
            .send()
            .await
            .expect("modern initialize");
        let modern_status = modern_initialize.status();
        let text = modern_initialize
            .text()
            .await
            .expect("modern initialize body");
        assert_eq!(modern_status, reqwest::StatusCode::OK);
        let body = jsonrpc_response(&text, 2);
        assert_eq!(body["error"]["code"], -32022, "{body:#}");
        assert!(body.get("result").is_none(), "{body:#}");

        for (version, code) in [("2026-07-28", -32022), ("2025-11-25", -32600)] {
            for (method, extra) in [
                ("server/discover", serde_json::json!({})),
                ("tools/list", serde_json::json!({})),
                ("prompts/list", serde_json::json!({})),
                ("resources/list", serde_json::json!({})),
                ("resources/templates/list", serde_json::json!({})),
                (
                    "completion/complete",
                    serde_json::json!({
                        "ref": {"type":"ref/prompt", "name":"legacy-probe"},
                        "argument": {"name":"query", "value":""}
                    }),
                ),
                (
                    "tools/call",
                    serde_json::json!({"name": "status", "arguments": {}}),
                ),
            ] {
                let mut params = extra;
                params["_meta"] = serde_json::json!({
                    "io.modelcontextprotocol/protocolVersion": version,
                    "io.modelcontextprotocol/clientCapabilities": {},
                    "io.modelcontextprotocol/clientInfo": {"name": "modern-probe", "version": "1"}
                });
                let response = client
                .post(format!("http://{local_addr}/mcp"))
                .header("mcp-protocol-version", version)
                .header("mcp-method", method)
                .header("mcp-name", "status")
                .header(
                    reqwest::header::ACCEPT,
                    "application/json, text/event-stream",
                )
                .json(
                    &serde_json::json!({"jsonrpc":"2.0", "id":1, "method":method, "params":params}),
                )
                .send()
                .await
                .expect("modern request");
                let text = response.text().await.expect("error response body");
                let body = jsonrpc_response(&text, 1);
                let expected = if method == "server/discover" && version == "2025-11-25" {
                    -32601
                } else {
                    code
                };
                assert_eq!(body["error"]["code"], expected, "{body:#}");
                assert!(body.get("result").is_none(), "{body:#}");
            }
        }
        task.abort();
        let _ = task.await;
    }

    /// Bind an ephemeral port (`--port 0` equivalent), then prove the daemon
    /// serves both `/health` (plain HTTP GET) and `/mcp` (a real MCP
    /// `initialize` + `tools/list` round trip via rmcp's streamable-HTTP
    /// client transport) on the same loopback listener — same tool surface
    /// as stdio mode, per #938 item 3/6.
    #[tokio::test]
    async fn daemon_serves_health_and_mcp_initialize_over_loopback_http() {
        install_tls_provider();
        let (listener, local_addr) = bind_loopback(0).await.expect("bind ephemeral port");
        assert_eq!(
            local_addr.ip(),
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            "must bind loopback only"
        );

        let serve_task = tokio::spawn(run(listener, boot()));

        // /health answers 200 over plain HTTP.
        let health_url = format!("http://{local_addr}/health");
        let resp =
            tokio::time::timeout(std::time::Duration::from_secs(5), reqwest::get(&health_url))
                .await
                .expect("GET /health timed out")
                .expect("GET /health");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = resp.json().await.expect("health json");
        assert_eq!(body["status"], "ok");
        assert_eq!(body["bind"], "127.0.0.1");

        // Raw malformed JSON is intercepted before rmcp's extractor can turn
        // it into a plain-text 415. A non-JSON content type still belongs to
        // rmcp and remains a genuine 415.
        let mcp_url = format!("http://{local_addr}/mcp");
        let malformed = reqwest::Client::new()
            .post(&mcp_url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(
                reqwest::header::ACCEPT,
                "application/json, text/event-stream",
            )
            .body(br#"{"jsonrpc":"2.0","method":"tools/list""#.to_vec())
            .send()
            .await
            .expect("POST malformed raw bytes");
        assert_eq!(malformed.status(), reqwest::StatusCode::BAD_REQUEST);
        assert_eq!(
            malformed.headers()[reqwest::header::CONTENT_TYPE],
            "application/json"
        );
        let malformed_body: serde_json::Value = malformed.json().await.expect("parse error JSON");
        assert_eq!(malformed_body["jsonrpc"], "2.0");
        assert!(malformed_body["id"].is_null());
        assert_eq!(malformed_body["error"]["code"], -32700);

        let genuine_415 = reqwest::Client::new()
            .post(&mcp_url)
            .header(reqwest::header::CONTENT_TYPE, "text/plain")
            .header(
                reqwest::header::ACCEPT,
                "application/json, text/event-stream",
            )
            .body("not json")
            .send()
            .await
            .expect("POST unsupported content type");
        assert_eq!(
            genuine_415.status(),
            reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE
        );

        // MCP initialize + tools/list round-trips over streamable HTTP at /mcp.
        use rmcp::transport::streamable_http_client::{
            StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
        };
        use rmcp::ServiceExt;

        let transport_config = StreamableHttpClientTransportConfig::with_uri(mcp_url);
        let transport = StreamableHttpClientTransport::from_config(transport_config);
        let client = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            ServiceExt::serve(
                rmcp::model::ClientConfig::default()
                    .with_protocol_version(rmcp::model::ProtocolVersion::LATEST_WITH_INITIALIZE),
                transport,
            ),
        )
        .await
        .expect("mcp initialize timed out")
        .expect("mcp initialize handshake");

        let peer = client.peer().clone();
        assert!(peer
            .list_prompts(None)
            .await
            .expect("legacy prompts")
            .prompts
            .is_empty());
        assert!(peer
            .list_resources(None)
            .await
            .expect("legacy resources")
            .resources
            .is_empty());
        assert!(peer
            .list_resource_templates(None)
            .await
            .expect("legacy templates")
            .resource_templates
            .is_empty());
        let completion = peer
            .complete(
                serde_json::from_value(serde_json::json!({
                    "ref": {"type":"ref/prompt", "name":"legacy-probe"},
                    "argument": {"name":"query", "value":""}
                }))
                .expect("completion params"),
            )
            .await
            .expect("legacy completion");
        assert!(completion.completion.values.is_empty());
        let tools = tokio::time::timeout(std::time::Duration::from_secs(5), peer.list_tools(None))
            .await
            .expect("tools/list timed out")
            .expect("tools/list");
        let names: Vec<String> = tools.tools.iter().map(|t| t.name.to_string()).collect();
        let expected = [
            "save",
            "search",
            "get",
            "status",
            "hapi_memory",
            "hapi_save",
            "hapi_search",
            "hapi_runtime",
            "tachi_memory",
            "tachi_save",
            "tachi_search",
            "runtime_info",
        ];
        assert!(
            expected
                .iter()
                .all(|name| names.contains(&name.to_string())),
            "expected Quant-compatible MCP tool surface over HTTP, got {names:?}"
        );

        drop(client);
        serve_task.abort();
    }

    #[test]
    fn loopback_host_names_follow_the_mcp_allowlist() {
        for host in [
            "localhost",
            "LOCALHOST",
            "localhost:6919",
            "127.0.0.1",
            "127.0.0.1:6919",
            "[::1]",
            "[::1]:1",
        ] {
            assert!(is_loopback_host(host), "{host}");
        }
        for host in [
            "example.com",
            "non-loopback.invalid:6919",
            "127.0.0.1.example.com",
            "localhost.attacker.example",
            "127.0.0.1:abc",
            "127.0.0.1:",
            "0.0.0.0",
            "::1",
            "[::1",
            "[::1]junk",
            "[::1].attacker.example",
            "[::1]:",
            "[::1]:x",
            "[::1]:99999",
            "[localhost]",
            "[localhost]:6919",
            "[127.0.0.1]",
            "127.0.0.1:99999",
            "",
        ] {
            assert!(!is_loopback_host(host), "{host:?}");
        }
    }

    #[tokio::test]
    async fn health_and_mcp_reject_non_loopback_or_missing_host_and_allow_loopback() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        install_tls_provider();
        let (listener, local_addr) = bind_loopback(0).await.expect("bind ephemeral port");
        let port = local_addr.port();
        let task = tokio::spawn(run(listener, boot()));
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let health_url = format!("http://{local_addr}/health");
        let mcp_url = format!("http://{local_addr}/mcp");

        for host in [
            "127.0.0.1".to_string(),
            format!("127.0.0.1:{port}"),
            "localhost".to_string(),
            format!("LOCALHOST:{port}"),
            "[::1]".to_string(),
            format!("[::1]:{port}"),
        ] {
            let resp = client
                .get(&health_url)
                .header(reqwest::header::HOST, &host)
                .send()
                .await
                .expect("GET /health with loopback Host");
            assert_eq!(resp.status(), reqwest::StatusCode::OK, "Host {host}");
        }

        for host in [
            format!("non-loopback.invalid:{port}"),
            "attacker.example".to_string(),
            "127.0.0.1.attacker.example".to_string(),
            "localhost.attacker.example".to_string(),
            "127.0.0.1:".to_string(),
            "[::1]junk".to_string(),
        ] {
            let resp = client
                .get(&health_url)
                .header(reqwest::header::HOST, &host)
                .send()
                .await
                .expect("GET /health with non-loopback Host");
            assert_eq!(
                resp.status(),
                reqwest::StatusCode::FORBIDDEN,
                "GET /health Host {host:?}"
            );
            let body: serde_json::Value = resp.json().await.expect("403 json body");
            assert_eq!(
                body,
                serde_json::json!({ "error": "Host header is not allowed" })
            );

            let mcp_resp = client
                .post(&mcp_url)
                .header(reqwest::header::HOST, &host)
                .header(
                    reqwest::header::ACCEPT,
                    "application/json, text/event-stream",
                )
                .json(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2025-11-25",
                        "capabilities": {},
                        "clientInfo": { "name": "host-check", "version": "1.0" }
                    }
                }))
                .send()
                .await
                .expect("POST /mcp with non-loopback Host");
            assert_eq!(
                mcp_resp.status(),
                reqwest::StatusCode::FORBIDDEN,
                "POST /mcp Host {host:?}"
            );
        }

        // HTTP/1.0 request omitting the Host header must also be rejected with 403.
        let mut stream = tokio::net::TcpStream::connect(local_addr)
            .await
            .expect("connect raw tcp");
        stream
            .write_all(b"GET /health HTTP/1.0\r\n\r\n")
            .await
            .expect("write raw request");
        let mut raw_response = String::new();
        stream
            .read_to_string(&mut raw_response)
            .await
            .expect("read raw response");
        assert!(
            raw_response.starts_with("HTTP/1.0 403") || raw_response.starts_with("HTTP/1.1 403"),
            "missing Host header must return 403, got: {raw_response:?}"
        );
        assert!(
            raw_response.contains("Host header is not allowed"),
            "expected JSON error message for missing Host, got: {raw_response:?}"
        );

        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn mcp_rejects_browser_origin_and_allows_requests_without_origin() {
        install_tls_provider();
        let (listener, local_addr) = bind_loopback(0).await.expect("bind ephemeral port");
        let port = local_addr.port();
        let task = tokio::spawn(run(listener, boot()));
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let mcp_url = format!("http://{local_addr}/mcp");
        let initialize = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "header-check", "version": "1.0" }
            }
        });

        // Requests without an Origin header continue to succeed with HTTP 200.
        let ok_resp = client
            .post(&mcp_url)
            .header(reqwest::header::HOST, format!("127.0.0.1:{port}"))
            .header(
                reqwest::header::ACCEPT,
                "application/json, text/event-stream",
            )
            .json(&initialize)
            .send()
            .await
            .expect("POST /mcp without Origin");
        assert_eq!(ok_resp.status(), reqwest::StatusCode::OK);

        // Requests carrying any Origin header are rejected with HTTP 403.
        for origin in [
            "https://untrusted.invalid".to_string(),
            "http://localhost:8080".to_string(),
            format!("http://127.0.0.1:{port}"),
            "null".to_string(),
        ] {
            let resp = client
                .post(&mcp_url)
                .header(reqwest::header::HOST, format!("127.0.0.1:{port}"))
                .header(reqwest::header::ORIGIN, &origin)
                .header(
                    reqwest::header::ACCEPT,
                    "application/json, text/event-stream",
                )
                .json(&initialize)
                .send()
                .await
                .expect("POST /mcp with Origin");
            assert_eq!(
                resp.status(),
                reqwest::StatusCode::FORBIDDEN,
                "Origin {origin}"
            );
        }

        task.abort();
        let _ = task.await;
    }
}
