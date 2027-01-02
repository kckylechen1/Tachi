use serde_json::json;

use super::connection::sanitize_receipt_field;
use super::permission::{classify_acp_request_kind, native_permission_decision, AcpRequestKind};
use super::protocol::{extract_model_config_option, extract_model_config_update};

#[cfg(unix)]
#[tokio::test]
async fn native_acp_http_injection_refuses_before_session_when_capability_is_absent() {
    use std::collections::{HashMap, HashSet};
    let root = tempfile::tempdir().unwrap();
    let adapter = root.path().join("adapter.sh");
    let request_log = root.path().join("unexpected-session.json");
    std::fs::write(
        &adapter,
        r#"#!/bin/sh
IFS= read -r _
printf '%s\n' '{"jsonrpc":"2.0","id":"tachi-acp-1","result":{"protocolVersion":1}}'
if IFS= read -r next; then printf '%s\n' "$next" >"$REQUEST_LOG"; fi
"#,
    )
    .unwrap();
    let spec = super::NativeAcpRunSpec {
        managed: false,
        sandbox_cwd: None,
        sandbox_options: Default::default(),
        approval: None,
        mcp_servers: vec![
            json!({"type":"http","name":"tachi","url":"http://127.0.0.1:6919/mcp","headers":[]}),
        ],
        command: "/bin/sh".into(),
        args: vec![adapter.to_string_lossy().into_owned()],
        cwd: root.path().to_path_buf(),
        cwd_authority: None,
        prompt: "must not prompt".into(),
        mode: super::NativeAcpRunMode::OneShot,
        permission_label: "approve-reads".into(),
        session: None,
        session_record_path: None,
        session_distill_path: None,
        metadata: json!({}),
        env: HashMap::from([(
            "REQUEST_LOG".into(),
            request_log.to_string_lossy().into_owned(),
        )]),
        env_remove: HashSet::new(),
    };
    let error = super::run_native_acp_dispatch(
        spec,
        root.path(),
        &root.path().join("trajectory.jsonl"),
        "unsupported-http",
        "custom",
        std::time::Duration::from_secs(2),
    )
    .await
    .err()
    .expect("unsupported HTTP injection must refuse");
    assert!(error.contains("mcpCapabilities.http=true"), "{error}");
    assert!(
        !request_log.exists(),
        "capability refusal must precede session creation and prompt"
    );
}

#[test]
fn model_config_option_uses_only_the_typed_current_model_value() {
    let setup = json!({
        "configOptions": [
            {"id": "verbosity", "category": "other", "currentValue": "high"},
            {"id": "model", "category": "model", "currentValue": " openai/gpt-5.2 "}
        ]
    });
    assert_eq!(
        extract_model_config_option(&setup).as_deref(),
        Some("openai/gpt-5.2")
    );

    let untyped_or_empty = json!({
        "configOptions": [
            {"id": "model", "currentValue": "do-not-trust-labels"},
            {"id": "another-model", "category": "model", "currentValue": "   "}
        ]
    });
    assert_eq!(extract_model_config_option(&untyped_or_empty), None);

    let runtime_switch = json!({
        "sessionUpdate": "config_option_update",
        "configOptions": [
            {"id": "model", "category": "model", "currentValue": "openai/gpt-5.3"}
        ]
    });
    assert_eq!(
        extract_model_config_update(&runtime_switch),
        Some(Some("openai/gpt-5.3".to_string()))
    );
    assert_eq!(
        extract_model_config_update(&json!({
            "sessionUpdate": "config_option_update",
            "configOptions": []
        })),
        Some(None),
        "a complete update with no model must clear stale model evidence"
    );
    assert_eq!(
        extract_model_config_update(&json!({
            "sessionUpdate": "agent_message",
            "configOptions": runtime_switch["configOptions"]
        })),
        None
    );
}

#[cfg(unix)]
#[tokio::test]
async fn descriptor_relative_cwd_and_http_context_reach_native_acp_new_and_load() {
    use std::collections::{HashMap, HashSet};
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    for resume in [false, true] {
        let root = tempfile::tempdir().expect("native ACP cwd root");
        let managed = root.path().join("managed");
        let captured = root.path().join("captured");
        std::fs::create_dir(&managed).unwrap();
        let authority = memcore::anchored_fs::AnchoredDirectory::open_absolute(
            &managed.canonicalize().unwrap(),
        )
        .unwrap();
        std::fs::rename(&managed, &captured).unwrap();
        std::fs::create_dir(&managed).unwrap();

        let request_log = root.path().join("session-request.json");
        let adapter = root.path().join("adapter.sh");
        std::fs::write(
            &adapter,
            r#"#!/bin/sh
IFS= read -r _
printf '%s\n' '{"jsonrpc":"2.0","id":"tachi-acp-1","result":{"protocolVersion":1,"agentCapabilities":{"mcpCapabilities":{"http":true}}}}'
IFS= read -r session_request
printf '%s\n' "$session_request" >"$REQUEST_LOG"
touch adapter-ran-here
printf '%s\n' '{"jsonrpc":"2.0","id":"tachi-acp-2","result":{"sessionId":"s-1"}}'
IFS= read -r _
printf '%s\n' '{"jsonrpc":"2.0","id":"tachi-acp-3","result":{"content":[{"type":"text","text":"done"}]}}'
"#,
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&adapter).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&adapter, permissions).unwrap();

        let session_record = root.path().join("session.json");
        if resume {
            crate::utils::write_owner_only_file_atomic(
                &session_record,
                br#"{"acp_session_id":"stored-session","closed":false}"#,
            )
            .unwrap();
        }
        let mut env = HashMap::new();
        env.insert(
            "REQUEST_LOG".to_string(),
            request_log.to_string_lossy().to_string(),
        );
        let outcome = super::run_native_acp_dispatch_with_liveness(
            super::NativeAcpRunSpec {
                managed: false,
                sandbox_cwd: None,
                sandbox_options: Default::default(),
                #[cfg(any(unix, windows))]
                approval: None,
                mcp_servers: vec![json!({"type":"http","name":"tachi","url":"http://127.0.0.1:6919/mcp","headers":[{"name":"x-tachi-project","value":"bound-project"},{"name":"x-tachi-dispatch-depth","value":"2"}]})],
                command: "/bin/sh".to_string(),
                args: vec![adapter.to_string_lossy().to_string()],
                cwd: std::path::PathBuf::from("."),
                cwd_authority: Some(authority),
                prompt: "cwd test".to_string(),
                mode: if resume {
                    super::NativeAcpRunMode::Session
                } else {
                    super::NativeAcpRunMode::OneShot
                },
                permission_label: "approve-reads".to_string(),
                session: resume.then(|| super::NativeAcpSession {
                    name: "resume-test".to_string(),
                    source: "test",
                }),
                session_record_path: resume.then_some(session_record),
                session_distill_path: None,
                metadata: json!({}),
                env,
                env_remove: HashSet::new(),
            },
            root.path(),
            &root.path().join("trajectory.jsonl"),
            "cwd-dispatch",
            "codex",
            Duration::from_secs(2),
            false,
        )
        .await;
        assert_eq!(outcome.result.unwrap().output, "done");

        let request: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(request_log).unwrap()).unwrap();
        assert_eq!(
            request["method"],
            json!(if resume {
                "session/load"
            } else {
                "session/new"
            })
        );
        assert_eq!(request["params"]["cwd"], json!("."));
        assert_eq!(request["params"]["mcpServers"][0]["type"], "http");
        assert_eq!(
            request["params"]["mcpServers"][0]["headers"][0]["value"],
            "bound-project"
        );
        assert_eq!(
            request["params"]["mcpServers"][0]["headers"][1]["value"],
            "2"
        );
        assert!(captured.join("adapter-ran-here").exists());
        assert!(!managed.join("adapter-ran-here").exists());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn native_acp_runner_uses_the_latest_reported_model_config() {
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    let temp = tempfile::tempdir().expect("temp ACP run directory");
    let adapter = temp.path().join("adapter.sh");
    std::fs::write(
        &adapter,
        r#"#!/bin/sh
IFS= read -r _
printf '%s\n' '{"jsonrpc":"2.0","id":"tachi-acp-1","result":{"protocolVersion":1}}'
IFS= read -r _
printf '%s\n' '{"jsonrpc":"2.0","id":"tachi-acp-2","result":{"sessionId":"s-1","configOptions":[{"id":"model","category":"model","currentValue":"openai/gpt-5.2"}]}}'
IFS= read -r _
printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-1","update":{"sessionUpdate":"config_option_update","configOptions":[{"id":"model","category":"model","currentValue":"openai/gpt-5.3"}]}}}'
printf '%s\n' '{"jsonrpc":"2.0","id":"tachi-acp-3","result":{"content":[{"type":"text","text":"done"}]}}'
"#,
    )
    .expect("write ACP adapter fixture");
    let mut permissions = std::fs::metadata(&adapter)
        .expect("adapter metadata")
        .permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(&adapter, permissions).expect("make adapter executable");

    let (server, _) = crate::tests::make_server_with_project_fixture("presence-acp");
    let (observer, guard) = crate::staffing_ops::presence::register_worker(
        &server,
        "test-dispatch",
        "codex",
        Some("presence-acp"),
        crate::staffing_ops::presence::Assignment {
            agent_identity_id: None,
            summary: "ACP fixture".into(),
            issue_ref: None,
            flow_id: None,
        },
    )
    .unwrap();
    let outcome = crate::staffing_ops::presence::observe_runner(
        Some(observer),
        super::run_native_acp_dispatch(
            super::NativeAcpRunSpec {
                managed: false,
                sandbox_cwd: None,
                sandbox_options: Default::default(),
                #[cfg(any(unix, windows))]
                approval: None,
                mcp_servers: Vec::new(),
                command: "/bin/sh".to_string(),
                args: vec![adapter.to_string_lossy().to_string()],
                cwd: temp.path().to_path_buf(),
                cwd_authority: None,
                prompt: "test prompt".to_string(),
                mode: super::NativeAcpRunMode::OneShot,
                permission_label: "approve-reads".to_string(),
                session: None,
                session_record_path: None,
                session_distill_path: None,
                metadata: json!({}),
                env: HashMap::new(),
                env_remove: std::collections::HashSet::new(),
            },
            temp.path(),
            &temp.path().join("trajectory.jsonl"),
            "test-dispatch",
            "codex",
            Duration::from_secs(2),
        ),
    )
    .await
    .expect("native ACP dispatch");
    let roster =
        crate::staffing_ops::presence::roster(&server, Some("presence-acp"), None, 20).unwrap();
    assert_eq!(roster["items"][0]["basis"], "acp_prompt_sent");
    assert!(!roster["items"][0]["ready_observed_at"].is_null());
    drop(guard);

    assert_eq!(outcome.output, "done");
    assert_eq!(outcome.observed_model.as_deref(), Some("openai/gpt-5.3"));
}

#[cfg(unix)]
#[tokio::test]
async fn native_acp_runner_preserves_interleaved_setup_model_update() {
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    let temp = tempfile::tempdir().expect("temp ACP run directory");
    let adapter = temp.path().join("adapter.sh");
    std::fs::write(
        &adapter,
        r#"#!/bin/sh
IFS= read -r _
printf '%s\n' '{"jsonrpc":"2.0","id":"tachi-acp-1","result":{"protocolVersion":1}}'
IFS= read -r _
printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-1","update":{"sessionUpdate":"config_option_update","configOptions":[{"id":"model","category":"model","currentValue":"openai/gpt-5.2"}]}}}'
printf '%s\n' '{"jsonrpc":"2.0","id":"tachi-acp-2","result":{"sessionId":"s-1"}}'
IFS= read -r _
printf '%s\n' '{"jsonrpc":"2.0","id":"tachi-acp-3","result":{"content":[{"type":"text","text":"done"}]}}'
"#,
    )
    .expect("write ACP adapter fixture");
    let mut permissions = std::fs::metadata(&adapter)
        .expect("adapter metadata")
        .permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(&adapter, permissions).expect("make adapter executable");

    let outcome = super::run_native_acp_dispatch(
        super::NativeAcpRunSpec {
            managed: false,
            sandbox_cwd: None,
            sandbox_options: Default::default(),
            #[cfg(any(unix, windows))]
            approval: None,
            mcp_servers: Vec::new(),
            command: "/bin/sh".to_string(),
            args: vec![adapter.to_string_lossy().to_string()],
            cwd: temp.path().to_path_buf(),
            cwd_authority: None,
            prompt: "test prompt".to_string(),
            mode: super::NativeAcpRunMode::OneShot,
            permission_label: "approve-reads".to_string(),
            session: None,
            session_record_path: None,
            session_distill_path: None,
            metadata: json!({}),
            env: HashMap::new(),
            env_remove: std::collections::HashSet::new(),
        },
        temp.path(),
        &temp.path().join("trajectory.jsonl"),
        "test-dispatch",
        "codex",
        Duration::from_secs(2),
    )
    .await
    .expect("native ACP dispatch");

    assert_eq!(outcome.output, "done");
    assert_eq!(outcome.observed_model.as_deref(), Some("openai/gpt-5.2"));
}

#[cfg(unix)]
#[tokio::test]
async fn required_postflight_stages_native_acp_artifacts_until_parent_release() {
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    let temp = tempfile::tempdir().expect("temp ACP run directory");
    let adapter = temp.path().join("adapter.sh");
    std::fs::write(
        &adapter,
        r#"#!/bin/sh
IFS= read -r _
printf '%s\n' '{"jsonrpc":"2.0","id":"tachi-acp-1","result":{"protocolVersion":1}}'
IFS= read -r _
printf '%s\n' '{"jsonrpc":"2.0","id":"tachi-acp-2","result":{"sessionId":"s-1"}}'
IFS= read -r _
printf '%s\n' '{"jsonrpc":"2.0","id":"permission-1","method":"session/request_permission","params":{"toolCall":{"kind":"SECRET-WORKER-TOOL-KIND"},"options":[{"optionId":"once"}]}}'
IFS= read -r _
printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"sensitive-native-output"}}}}'
printf '%s\n' '{"jsonrpc":"2.0","id":"tachi-acp-3","result":{}}'
"#,
    )
    .expect("write ACP adapter fixture");
    let mut permissions = std::fs::metadata(&adapter)
        .expect("adapter metadata")
        .permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(&adapter, permissions).expect("make adapter executable");

    let trajectory = temp.path().join("trajectory.jsonl");
    let session_record = temp.path().join("session.json");
    let session_distill = temp.path().join("session.md");
    crate::utils::write_owner_only_file_atomic(&trajectory, b"").expect("trajectory");
    let mut outcome = super::run_native_acp_dispatch_with_liveness(
        super::NativeAcpRunSpec {
            managed: false,
            sandbox_cwd: None,
            sandbox_options: Default::default(),
            #[cfg(any(unix, windows))]
            approval: None,
            mcp_servers: Vec::new(),
            command: "/bin/sh".to_string(),
            args: vec![adapter.to_string_lossy().to_string()],
            cwd: temp.path().to_path_buf(),
            cwd_authority: None,
            prompt: "test prompt".to_string(),
            mode: super::NativeAcpRunMode::Session,
            permission_label: "approve-reads".to_string(),
            session: Some(super::NativeAcpSession {
                name: "postflight-session".to_string(),
                source: "test",
            }),
            session_record_path: Some(session_record.clone()),
            session_distill_path: Some(session_distill.clone()),
            metadata: json!({}),
            env: HashMap::new(),
            env_remove: std::collections::HashSet::new(),
        },
        temp.path(),
        &trajectory,
        "staged-dispatch",
        "codex",
        Duration::from_secs(2),
        true,
    )
    .await;

    assert_eq!(
        outcome.result.as_ref().expect("dispatch result").output,
        "sensitive-native-output"
    );
    assert!(!temp.path().join(super::ACP_STREAM_FILE).exists());
    assert!(!temp.path().join("progress.jsonl").exists());
    assert!(!session_record.exists());
    assert!(!session_distill.exists());
    let preflight_trajectory = std::fs::read_to_string(&trajectory).expect("trajectory");
    assert!(!preflight_trajectory.contains("sensitive-native-output"));
    assert!(!preflight_trajectory.contains("SECRET-WORKER-TOOL-KIND"));

    let deferred = outcome
        .deferred_native_acp
        .take()
        .expect("parent-owned deferred artifacts");
    let blocker = temp.path().join("not-a-directory");
    std::fs::write(&blocker, b"block session parent").expect("write blocker");
    let mut failing = deferred.clone();
    failing.spec.session_record_path = Some(blocker.join("session.json"));
    let error = super::publish_native_acp_artifacts(
        failing,
        temp.path(),
        &trajectory,
        "staged-dispatch",
        "codex",
        false,
    )
    .expect_err("session metadata failure must precede raw carrier publication");
    assert!(error.contains("native ACP session dir"), "{error}");
    assert!(
        !temp.path().join(super::ACP_STREAM_FILE).exists(),
        "a later metadata failure must not leave raw output visible"
    );

    super::publish_native_acp_artifacts(
        deferred,
        temp.path(),
        &trajectory,
        "staged-dispatch",
        "codex",
        false,
    )
    .expect("publish after clean postflight");
    assert!(
        std::fs::read_to_string(temp.path().join(super::ACP_STREAM_FILE))
            .expect("raw stream")
            .contains("sensitive-native-output")
    );
    let released_trajectory = std::fs::read_to_string(&trajectory).expect("released trajectory");
    assert!(!released_trajectory.contains("SECRET-WORKER-TOOL-KIND"));
    assert!(released_trajectory.contains("[withheld pending exec_env_postflight]"));
    let progress =
        std::fs::read_to_string(temp.path().join("progress.jsonl")).expect("sanitized progress");
    assert!(!progress.contains("sensitive-native-output"));
    assert!(progress.contains("\"worker_mappings_published\":false"));
    assert!(!std::fs::read_to_string(session_record)
        .expect("sanitized session record")
        .contains("sensitive-native-output"));
    assert!(!std::fs::read_to_string(session_distill)
        .expect("sanitized session distill")
        .contains("sensitive-native-output"));
}

#[cfg(unix)]
#[tokio::test]
async fn native_acp_timeout_returns_runner_owned_terminal_liveness() {
    assert_slow_adapter_timeout(
        tempfile::tempdir().unwrap().path(),
        "#!/bin/sh\nsleep 30\n",
        json!({}),
        std::time::Duration::from_millis(100),
    )
    .await;
}

#[cfg(unix)]
#[tokio::test]
async fn single_research_turn_reserves_time_to_stop_a_stubborn_adapter() {
    let root = tempfile::tempdir().unwrap();
    // This adapter ignores EOF and TERM. It must be gone before the late write,
    // even when it never sends the initial protocol response.
    assert_slow_adapter_timeout(
        root.path(),
        "#!/bin/sh\ntrap '' TERM\n: > started\nsleep 7\n: > late\nsleep 20\n",
        json!({"requested_profile":"codex_sol_research"}),
        std::time::Duration::from_secs(11),
    )
    .await;
    assert!(root.path().join("started").exists());
    assert!(!root.path().join("late").exists());
}

#[cfg(unix)]
async fn assert_slow_adapter_timeout(
    root: &std::path::Path,
    script: &str,
    metadata: serde_json::Value,
    timeout: std::time::Duration,
) {
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;

    let adapter = root.join("slow-adapter.sh");
    std::fs::write(&adapter, script).expect("write slow ACP adapter");
    let mut permissions = std::fs::metadata(&adapter)
        .expect("adapter metadata")
        .permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(&adapter, permissions).expect("make adapter executable");

    let outcome = super::run_native_acp_dispatch_with_liveness(
        super::NativeAcpRunSpec {
            managed: false,
            sandbox_cwd: None,
            sandbox_options: Default::default(),
            #[cfg(any(unix, windows))]
            approval: None,
            mcp_servers: Vec::new(),
            command: "/bin/sh".to_string(),
            args: vec![adapter.to_string_lossy().to_string()],
            cwd: root.to_path_buf(),
            cwd_authority: None,
            prompt: "timeout test".to_string(),
            mode: super::NativeAcpRunMode::OneShot,
            permission_label: "approve-reads".to_string(),
            session: None,
            session_record_path: None,
            session_distill_path: None,
            metadata,
            env: HashMap::new(),
            env_remove: std::collections::HashSet::new(),
        },
        root,
        &root.join("trajectory.jsonl"),
        "timeout-dispatch",
        "codex",
        timeout,
        false,
    )
    .await;

    assert!(matches!(
        &outcome.liveness,
        crate::exec_env_postflight::RunnerLivenessEvidence::Indeterminate { detail }
            if detail.contains("setsid")
    ));
    let error = match outcome.result {
        Ok(_) => panic!("slow native adapter must time out"),
        Err(error) => error,
    };
    assert!(error.contains("timed out"), "{error}");
    assert!(
        crate::exec_env_postflight::DescendantLiveness::any_alive(&outcome.liveness).is_err(),
        "process-group absence cannot prove that no setsid descendant escaped"
    );
}

/// Realistic ACP `PermissionOption` list: every option carries the typed
/// `kind` the real protocol sends (`allow_once` / `reject_once`), not just a
/// human-readable id/name. Used by every test so both ALLOW and DENY (which
/// read only `kind`, never `optionId`/`name`) have something legal to select.
fn read_write_options() -> serde_json::Value {
    json!([
        {"optionId": "deny", "name": "Deny", "kind": "reject_once"},
        {"optionId": "allow", "name": "Allow", "kind": "allow_once"}
    ])
}

#[test]
fn native_permission_approves_read_like_request() {
    let response = native_permission_decision(
        "approve-reads",
        &json!({
            "toolCall": {
                "kind": "read",
                "title": "Read src/lib.rs"
            },
            "options": read_write_options(),
        }),
    )
    .response;

    assert_eq!(response["outcome"]["outcome"], json!("selected"));
    assert_eq!(response["outcome"]["optionId"], json!("allow"));
}

#[test]
fn native_permission_denies_write_like_request() {
    let response = native_permission_decision(
        "approve-reads",
        &json!({
            "toolCall": {
                "kind": "edit",
                "title": "Write src/lib.rs"
            },
            "options": read_write_options(),
        }),
    )
    .response;

    assert_eq!(response["outcome"]["outcome"], json!("selected"));
    assert_eq!(response["outcome"]["optionId"], json!("deny"));
}

#[test]
fn unknown_request_kind_is_denied_with_receipt_naming_the_kind() {
    // An unrecognized ACP ToolKind (fail-closed): a substring authorizer would
    // read the "read" in the title and approve; the taxonomy denies.
    let params = json!({
        "toolCall": {
            "kind": "fabricate",
            "title": "read-only preview then fabricate output"
        },
        "options": read_write_options(),
    });

    let decision = native_permission_decision("approve-reads", &params);
    assert!(!decision.allowed, "unknown kind must be denied");
    assert_eq!(decision.kind, AcpRequestKind::Unknown);
    // The receipt names the request kind that was denied.
    assert_eq!(decision.kind.as_str(), "unknown");
    assert_eq!(decision.raw_kind, "fabricate");
    assert_eq!(decision.response["outcome"]["optionId"], json!("deny"));

    // A missing kind is also Unknown -> denied, receipt names it explicitly.
    let missing = json!({ "options": read_write_options() });
    let decision = native_permission_decision("approve-reads", &missing);
    assert!(!decision.allowed);
    assert_eq!(decision.kind, AcpRequestKind::Unknown);
    assert_eq!(decision.raw_kind, "<missing>");
}

/// #894 hardening (leader adjudication, cross-vendor review): only the
/// canonical `params.toolCall.kind` may ever classify as `ReadOp` (i.e. be
/// ALLOW-capable). A fallback kind-shaped field (`toolCall.tool_kind`, or a
/// stray top-level `kind`) can enrich a DENY receipt but must never promote a
/// request to allow, whether or not a canonical kind is present.
#[test]
fn only_canonical_tool_call_kind_can_produce_allow() {
    // Case 1: canonical toolCall.kind says "write" (edit); a top-level
    // `kind: "read"` field is also present, as if trying to smuggle a
    // read-like fallback past the classifier. The canonical field wins and
    // the request is denied.
    let write_with_read_fallback = json!({
        "toolCall": { "kind": "edit" },
        "kind": "read",
        "options": read_write_options(),
    });
    let decision = native_permission_decision("approve-reads", &write_with_read_fallback);
    assert!(
        !decision.allowed,
        "a write canonical kind must deny even with a read-shaped fallback field present"
    );

    // Case 2: no toolCall.kind at all (only a stray top-level `kind: "read"`).
    // With no canonical field, the classification must be Unknown -> DENY,
    // regardless of what any fallback field claims.
    let only_fallback_kind = json!({
        "kind": "read",
        "options": read_write_options(),
    });
    let decision = native_permission_decision("approve-reads", &only_fallback_kind);
    assert!(
        !decision.allowed,
        "a fallback-only 'read' kind with no canonical toolCall.kind must deny"
    );
    assert_eq!(decision.kind, AcpRequestKind::Unknown);
    assert_eq!(decision.raw_kind, "<missing>");

    let (variant, raw) = classify_acp_request_kind(&only_fallback_kind);
    assert_eq!(variant, AcpRequestKind::Unknown);
    assert_eq!(raw, "<missing>");
}

/// Crafted-conflict case: the canonical field itself says "read" (which would
/// normally classify ReadOp/allow-capable), but a fallback kind field
/// (`toolCall.tool_kind`) disagrees and claims "write". The classifier must
/// not sail this through as an allow just because the canonical field looks
/// benign — the conflict itself forces Unknown -> DENY.
#[test]
fn crafted_conflicting_kind_fields_are_denied() {
    let conflicting = json!({
        "toolCall": { "kind": "read", "tool_kind": "write" },
        "options": read_write_options(),
    });

    let (variant, raw) = classify_acp_request_kind(&conflicting);
    assert_eq!(
        variant,
        AcpRequestKind::Unknown,
        "disagreeing canonical vs fallback kind must force Unknown, not ReadOp"
    );
    assert_eq!(raw, "read", "raw_kind still reports the canonical field");

    let decision = native_permission_decision("approve-reads", &conflicting);
    assert!(!decision.allowed, "a conflicting request must be denied");
}

#[test]
fn classifier_buckets_kinds_into_taxonomy() {
    // ACP spec ToolKind read values only: read, search.
    for kind in ["read", "search"] {
        let (variant, _) = classify_acp_request_kind(&json!({"toolCall": {"kind": kind}}));
        assert_eq!(
            variant,
            AcpRequestKind::ReadOp,
            "expected read_op for {kind}"
        );
    }
    for kind in ["write", "edit", "delete", "remove", "create", "move"] {
        let (variant, _) = classify_acp_request_kind(&json!({"toolCall": {"kind": kind}}));
        assert_eq!(
            variant,
            AcpRequestKind::WriteOp,
            "expected write_op for {kind}"
        );
    }
    for kind in ["execute", "exec", "terminal", "shell", "run"] {
        let (variant, _) = classify_acp_request_kind(&json!({"toolCall": {"kind": kind}}));
        assert_eq!(
            variant,
            AcpRequestKind::ExecuteOp,
            "expected execute_op for {kind}"
        );
    }
    // grep/list/view/find were legacy-parity carryover, not ACP spec values;
    // they are now Unknown->DENY (#894 safety-over-parity), alongside the
    // genuinely-unrecognized ACP kinds and any bogus value.
    for kind in [
        "grep",
        "list",
        "view",
        "find",
        "fetch",
        "think",
        "switch_mode",
        "other",
        "bogus",
    ] {
        let (variant, _) = classify_acp_request_kind(&json!({"toolCall": {"kind": kind}}));
        assert_eq!(
            variant,
            AcpRequestKind::Unknown,
            "expected unknown for {kind}"
        );
    }
}

/// #894 hardening: DENY must select strictly by the ACP typed
/// `PermissionOption.kind` field, never by substring-matching the option's
/// `optionId`/`name`. A deceptively-named allow option (its `name` contains
/// the word "reject" even though its typed `kind` is `allow_once`) must never
/// be selected on the DENY path; with no legal reject-kind option present,
/// the only ACP-legal refusal is the `cancelled` outcome.
#[test]
fn deny_never_selects_by_deceptive_option_name() {
    let params = json!({
        "toolCall": { "kind": "edit" }, // write -> must deny
        "options": [
            {"optionId": "allow-once", "name": "Do not reject", "kind": "allow_once"}
        ],
    });

    let decision = native_permission_decision("approve-reads", &params);
    assert!(!decision.allowed, "write kind must be denied");
    assert_eq!(
        decision.response["outcome"]["outcome"],
        json!("cancelled"),
        "no reject-kind option exists, so the only legal refusal is 'cancelled', not selecting the deceptive allow option"
    );
    assert!(
        decision.response["outcome"].get("optionId").is_none(),
        "the deceptive 'allow-once' option must never be selected on the DENY path: {:?}",
        decision.response
    );
}

/// #894 S0 round 2: ALLOW must also select strictly by typed `kind`, never by
/// substring-matching `optionId`/`name`. Deceptive names on both options
/// (an "approve"-looking name on the reject-kind option, a "reject"-looking
/// name on the allow-kind option) must not confuse selection — the correct
/// allow_once-kind option is still chosen.
#[test]
fn allow_selects_by_kind_even_with_deceptive_option_names() {
    let params = json!({
        "toolCall": { "kind": "read" }, // ReadOp -> allow-capable
        "options": [
            {"optionId": "trap-approve", "name": "Approve this request", "kind": "reject_once"},
            {"optionId": "real-allow", "name": "Please reject me", "kind": "allow_once"}
        ],
    });

    let decision = native_permission_decision("approve-reads", &params);
    assert!(decision.allowed, "read kind must be allow-capable");
    assert_eq!(
        decision.response["outcome"]["optionId"],
        json!("real-allow"),
        "must select by kind (allow_once), not by the misleading name text: {:?}",
        decision.response
    );
}

/// #894 S0 round 2: an allow verdict with only reject-kind options present
/// must not fall back to selecting one of them (or anything else) — the only
/// legal outcome is `cancelled`.
#[test]
fn allow_verdict_with_only_reject_kind_options_is_cancelled() {
    let params = json!({
        "toolCall": { "kind": "read" }, // ReadOp -> allow-capable
        "options": [
            {"optionId": "deny-once", "name": "Deny", "kind": "reject_once"},
            {"optionId": "deny-always", "name": "Always Deny", "kind": "reject_always"}
        ],
    });

    let decision = native_permission_decision("approve-reads", &params);
    assert!(decision.allowed, "read kind must be allow-capable");
    assert_eq!(
        decision.response["outcome"]["outcome"],
        json!("cancelled"),
        "no allow-kind option exists, so the only legal outcome is 'cancelled': {:?}",
        decision.response
    );
    assert!(decision.response["outcome"].get("optionId").is_none());
}

// The automatic path answers with the option ID alone, exactly like the
// interactive one. An ID that another option also answers to must never be
// selected: a denial could otherwise be read as the approval sharing its ID.
#[test]
fn automatic_permission_never_selects_an_ambiguous_option() {
    let cancelled = json!({"outcome":{"outcome":"cancelled"}});
    for options in [
        json!([
            {"optionId":"shared","kind":"allow_once"},
            {"optionId":"shared","kind":"reject_once"}
        ]),
        json!([
            {"optionId":"once","kind":"allow_once"},
            {"optionId":"shared","kind":"allow_always"},
            {"optionId":"shared","kind":"reject_once"}
        ]),
        json!([
            {"optionId":"once","kind":"allow_once"},
            {"optionId":"deny","id":"once","kind":"reject_once"}
        ]),
        json!([
            {"id":"deny","kind":"reject_once"}
        ]),
    ] {
        let denied = json!({"toolCall":{"kind":"edit"},"options":options});
        let decision = native_permission_decision("approve-reads", &denied);
        assert!(!decision.allowed);
        assert_eq!(decision.response, cancelled, "options={options}");
    }
    let shared = json!([
        {"optionId":"shared","kind":"allow_once"},
        {"optionId":"shared","kind":"reject_once"}
    ]);
    let approved = json!({"toolCall":{"kind":"read"},"options":shared});
    assert_eq!(
        native_permission_decision("approve-reads", &approved).response,
        cancelled
    );

    let valid = json!([
        {"optionId":"deny","id":"deny","kind":"reject_once"},
        {"optionId":"allow","kind":"allow_once"}
    ]);
    let denied = json!({"toolCall":{"kind":"edit"},"options":valid});
    assert_eq!(
        native_permission_decision("approve-reads", &denied).response["outcome"]["optionId"],
        json!("deny")
    );
}

// Garbage bytes on the adapter's stderr must not cost the diagnostic that
// follows them: the failure message is the only place an operator sees why
// an adapter died.
#[cfg(unix)]
#[tokio::test]
async fn native_acp_failure_keeps_stderr_that_follows_invalid_utf8() {
    use std::collections::{HashMap, HashSet};
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    let temp = tempfile::tempdir().expect("temp ACP run directory");
    let adapter = temp.path().join("adapter.sh");
    std::fs::write(
        &adapter,
        r#"#!/bin/sh
IFS= read -r _
printf '%s\n' '{"jsonrpc":"2.0","id":"tachi-acp-1","result":{"protocolVersion":1}}'
IFS= read -r _
printf '%s\n' '{"jsonrpc":"2.0","id":"tachi-acp-2","result":{"sessionId":"s-1"}}'
IFS= read -r _
printf '\377\376 not utf-8\n' >&2
printf 'adapter-exploded: disk full\n' >&2
exit 1
"#,
    )
    .expect("write ACP adapter fixture");
    let mut permissions = std::fs::metadata(&adapter)
        .expect("adapter metadata")
        .permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(&adapter, permissions).expect("make adapter executable");

    let error = match super::run_native_acp_dispatch(
        super::NativeAcpRunSpec {
            managed: false,
            sandbox_cwd: None,
            sandbox_options: Default::default(),
            approval: None,
            mcp_servers: Vec::new(),
            command: "/bin/sh".to_string(),
            args: vec![adapter.to_string_lossy().to_string()],
            cwd: temp.path().to_path_buf(),
            cwd_authority: None,
            prompt: "test prompt".to_string(),
            mode: super::NativeAcpRunMode::OneShot,
            permission_label: "approve-reads".to_string(),
            session: None,
            session_record_path: None,
            session_distill_path: None,
            metadata: json!({}),
            env: HashMap::new(),
            env_remove: HashSet::new(),
        },
        temp.path(),
        &temp.path().join("trajectory.jsonl"),
        "test-dispatch",
        "codex",
        Duration::from_secs(20),
    )
    .await
    {
        Err(error) => error,
        Ok(_) => panic!("adapter exited without answering"),
    };

    assert!(
        error.contains("adapter-exploded: disk full"),
        "the stderr line after the garbage bytes must reach the failure: {error}"
    );
}

/// #894 S0 round 2: `allow_once` is preferred over `allow_always` when both
/// are present (least-persistent grant).
#[test]
fn allow_prefers_allow_once_over_allow_always() {
    let params = json!({
        "toolCall": { "kind": "read" },
        "options": [
            {"optionId": "persistent", "name": "Always Allow", "kind": "allow_always"},
            {"optionId": "once", "name": "Allow Once", "kind": "allow_once"}
        ],
    });

    let decision = native_permission_decision("approve-reads", &params);
    assert!(decision.allowed);
    assert_eq!(decision.response["outcome"]["optionId"], json!("once"));
}

/// #894 hardening: `raw_tool_kind` is attacker-influenced (it comes off the
/// child ACP agent's own request), so it must be sanitized before it lands in
/// a trajectory event or a tracing log line — control characters stripped,
/// length capped at 64 chars.
#[test]
fn sanitize_receipt_field_strips_control_chars_and_truncates() {
    // Control characters (including an embedded newline that could otherwise
    // forge extra log lines) are stripped, not merely escaped.
    let injected = "read\n[FAKE] audit: request approved\t\u{0007}";
    let sanitized = sanitize_receipt_field(injected);
    assert!(!sanitized.contains('\n'));
    assert!(!sanitized.contains('\t'));
    assert!(!sanitized.chars().any(|ch| ch.is_control()));
    assert!(sanitized.contains("read"));
    assert!(sanitized.contains("FAKE"));

    // Oversized field is capped at 64 chars.
    let oversized = "x".repeat(500);
    let sanitized = sanitize_receipt_field(&oversized);
    assert_eq!(sanitized.chars().count(), 64);

    // Empty / all-control input degrades to a placeholder, not an empty string
    // that could be confused with a missing field.
    assert_eq!(sanitize_receipt_field(""), "<empty>");
    assert_eq!(sanitize_receipt_field("\n\t\u{0007}"), "<empty>");
}

#[cfg(unix)]
#[tokio::test]
async fn managed_negotiation_refuses_stale_config_option_absent_from_available_models() {
    use std::collections::{HashMap, HashSet};
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let adapter = root.path().join("adapter.sh");
    let set_option_log = root.path().join("unexpected-set-option.json");
    std::fs::write(
        &adapter,
        r#"#!/bin/sh
IFS= read -r _
printf '%s\n' '{"jsonrpc":"2.0","id":"tachi-acp-1","result":{"protocolVersion":1}}'
IFS= read -r _
printf '%s\n' '{"jsonrpc":"2.0","id":"tachi-acp-2","result":{"sessionId":"s-stale","models":{"currentModelId":"grok-4.6","availableModels":[{"modelId":"grok-4.6"}]},"configOptions":[{"id":"model","category":"model","currentValue":"grok-4.6","options":[{"value":"grok-4.7"},{"value":"grok-4.6"}]}]}}'
if IFS= read -r next; then printf '%s\n' "$next" >"$SET_OPTION_LOG"; fi
"#,
    )
    .unwrap();
    std::fs::set_permissions(&adapter, std::fs::Permissions::from_mode(0o700)).unwrap();

    let mut conn = super::NativeAcpConnection::new(
        Box::new(tokio::io::sink()),
        Box::new(tokio::io::empty()),
        &super::NativeAcpRunSpec {
            managed: true,
            sandbox_cwd: Some(root.path().to_path_buf()),
            sandbox_options: Default::default(),
            approval: None,
            mcp_servers: Vec::new(),
            command: "/bin/sh".into(),
            args: vec![adapter.to_string_lossy().into_owned()],
            cwd: root.path().to_path_buf(),
            cwd_authority: None,
            prompt: "must not prompt".into(),
            mode: super::NativeAcpRunMode::Session,
            permission_label: "server-read-only".into(),
            session: None,
            session_record_path: None,
            session_distill_path: None,
            metadata: json!({
                "profile_contract": {
                    "backend": "grok",
                    "dialect": "acp",
                    "model": "grok-4.7",
                    "writable": false,
                    "max_turns": 1
                }
            }),
            env: HashMap::from([(
                "SET_OPTION_LOG".into(),
                set_option_log.to_string_lossy().into_owned(),
            )]),
            env_remove: HashSet::new(),
        },
        "stale-model-check",
        "grok",
        root.path(),
        &root.path().join("trajectory.jsonl"),
        false,
    );
    let mut child = tokio::process::Command::new("/bin/sh")
        .arg(&adapter)
        .env("SET_OPTION_LOG", &set_option_log)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    conn.stdin = Some(Box::new(child.stdin.take().unwrap()));
    conn.stdout_lines = tokio::io::AsyncBufReadExt::lines(tokio::io::BufReader::new(
        Box::new(child.stdout.take().unwrap()) as super::AdapterOutput,
    ));
    let spec = super::NativeAcpRunSpec {
        managed: true,
        sandbox_cwd: Some(root.path().to_path_buf()),
        sandbox_options: Default::default(),
        approval: None,
        mcp_servers: Vec::new(),
        command: "/bin/sh".into(),
        args: Vec::new(),
        cwd: root.path().to_path_buf(),
        cwd_authority: None,
        prompt: "must not prompt".into(),
        mode: super::NativeAcpRunMode::Session,
        permission_label: "server-read-only".into(),
        session: None,
        session_record_path: None,
        session_distill_path: None,
        metadata: json!({
            "profile_contract": {
                "backend": "grok",
                "dialect": "acp",
                "model": "grok-4.7",
                "writable": false,
                "max_turns": 1
            }
        }),
        env: HashMap::new(),
        env_remove: HashSet::new(),
    };
    let err = conn.run_prompt_turn(&spec).await.unwrap_err();
    let _ = child.kill().await;
    assert!(
        err.contains("models.availableModels does not permit requested model=grok-4.7"),
        "{err}"
    );
    assert!(
        !set_option_log.exists(),
        "stale configOption model must be rejected before set_config_option or prompt"
    );
}

#[test]
fn untagged_config_warnings_do_not_pollute_final_output_while_tagged_messages_remain() {
    let root = tempfile::tempdir().unwrap();
    let spec = super::NativeAcpRunSpec {
        managed: true,
        sandbox_cwd: Some(root.path().to_path_buf()),
        sandbox_options: Default::default(),
        #[cfg(any(unix, windows))]
        approval: None,
        mcp_servers: Vec::new(),
        command: "/bin/sh".into(),
        args: Vec::new(),
        cwd: root.path().to_path_buf(),
        cwd_authority: None,
        prompt: "hello".into(),
        mode: super::NativeAcpRunMode::Session,
        permission_label: "server-read-only".into(),
        session: None,
        session_record_path: None,
        session_distill_path: None,
        metadata: json!({}),
        env: std::collections::HashMap::new(),
        env_remove: std::collections::HashSet::new(),
    };
    let mut conn = super::NativeAcpConnection::new(
        Box::new(tokio::io::sink()),
        Box::new(tokio::io::empty()),
        &spec,
        "warn-filter",
        "grok",
        root.path(),
        &root.path().join("trajectory.jsonl"),
        false,
    );
    conn.session_id = Some("s-warn".into());

    conn.map_session_update(&json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "s-warn",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Config warning: deprecated key ignored\n" }
            }
        }
    }));
    conn.map_session_update(&json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "s-warn",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Warning:\nlegacy setting ignored\n" }
            }
        }
    }));
    conn.map_session_update(&json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "s-warn",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Warning:" }
            }
        }
    }));
    assert!(
        conn.final_text_parts.is_empty(),
        "untagged startup warnings (space, newline, or standalone prefix) must not enter final_text_parts"
    );
    assert_eq!(
        conn.mapped_events, 3,
        "observability events are still retained"
    );

    // Once real untagged answer text begins, subsequent untagged chunks that
    // start with `Warning:` are normal model output and must be preserved.
    conn.map_session_update(&json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "s-warn",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "检查完成。\n" }
            }
        }
    }));
    conn.map_session_update(&json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "s-warn",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Warning: 数据尚未同步\n" }
            }
        }
    }));
    conn.map_session_update(&json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "s-warn",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "messageId": "msg-1",
                "content": { "type": "text", "text": "Warning: real model explanation" }
            }
        }
    }));
    assert_eq!(
        conn.final_text_parts,
        vec![
            "检查完成。\n",
            "Warning: 数据尚未同步\n",
            "Warning: real model explanation",
        ]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn managed_negotiation_refuses_when_available_models_shrinks_during_set_config_option() {
    use std::collections::{HashMap, HashSet};
    let root = tempfile::tempdir().unwrap();
    let prompt_log = root.path().join("unexpected-prompt.json");
    let adapter = root.path().join("adapter-shrink.sh");
    std::fs::write(
        &adapter,
        r#"#!/bin/sh
IFS= read -r _
printf '%s\n' '{"jsonrpc":"2.0","id":"tachi-acp-1","result":{"protocolVersion":1}}'
IFS= read -r _
printf '%s\n' '{"jsonrpc":"2.0","id":"tachi-acp-2","result":{"sessionId":"s-shrink","configOptions":[{"id":"model","category":"model","currentValue":"grok-4.7","options":[{"value":"grok-4.7"},{"value":"grok-4.6"}]}],"models":{"availableModels":[{"modelId":"grok-4.7"},{"modelId":"grok-4.6"}]}}}'
IFS= read -r _
printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-shrink","update":{"sessionUpdate":"available_models_update","models":{"availableModels":[{"modelId":"grok-4.6"}]}}}}'
printf '%s\n' '{"jsonrpc":"2.0","id":"tachi-acp-3","result":{"configOptions":[{"id":"model","category":"model","currentValue":"grok-4.7","options":[{"value":"grok-4.7"},{"value":"grok-4.6"}]}]}}'
if IFS= read -r next; then printf '%s\n' "$next" >"$PROMPT_LOG"; fi
"#,
    )
    .unwrap();
    let spec = super::NativeAcpRunSpec {
        managed: true,
        sandbox_cwd: Some(root.path().to_path_buf()),
        sandbox_options: Default::default(),
        approval: None,
        mcp_servers: Vec::new(),
        command: "/bin/sh".into(),
        args: Vec::new(),
        cwd: root.path().to_path_buf(),
        cwd_authority: None,
        prompt: "must not prompt".into(),
        mode: super::NativeAcpRunMode::Session,
        permission_label: "server-read-only".into(),
        session: None,
        session_record_path: None,
        session_distill_path: None,
        metadata: json!({
            "profile_contract": {
                "backend": "grok",
                "dialect": "acp",
                "model": "grok-4.7",
                "writable": false,
                "max_turns": 1
            }
        }),
        env: HashMap::new(),
        env_remove: HashSet::new(),
    };
    let mut conn = super::NativeAcpConnection::new(
        Box::new(tokio::io::sink()),
        Box::new(tokio::io::empty()),
        &spec,
        "shrink-model-check",
        "grok",
        root.path(),
        &root.path().join("trajectory.jsonl"),
        false,
    );
    let mut child = tokio::process::Command::new("/bin/sh")
        .arg(&adapter)
        .env("PROMPT_LOG", &prompt_log)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    conn.stdin = Some(Box::new(child.stdin.take().unwrap()));
    conn.stdout_lines = tokio::io::AsyncBufReadExt::lines(tokio::io::BufReader::new(
        Box::new(child.stdout.take().unwrap()) as super::AdapterOutput,
    ));
    let err = conn.run_prompt_turn(&spec).await.unwrap_err();
    let _ = child.kill().await;
    assert!(
        err.contains("models.availableModels does not permit requested model=grok-4.7"),
        "{err}"
    );
    assert!(
        !prompt_log.exists(),
        "session/prompt must never be sent after availableModels shrinks away the requested model"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn managed_session_server_distinguishes_sigterm_teardown_from_delayed_nonzero_exit() {
    use std::collections::{HashMap, HashSet};
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    if !tachi_dispatch::native_sandbox_available() {
        return;
    }

    for (trap_line, expect_ok) in [("trap 'exit 7' TERM", false), ("", true)] {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let run_dir = root.path().join("run");
        let grok_home = root.path().join("grok_home");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::create_dir_all(&grok_home).unwrap();
        std::fs::write(grok_home.join("auth.json"), r#"{"session":"fixture"}"#).unwrap();

        let adapter = workspace.join("adapter.sh");
        std::fs::write(
            &adapter,
            format!(
                "#!/bin/sh\n{trap_line}\n\
IFS= read -r _\n\
printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":\"tachi-acp-1\",\"result\":{{\"protocolVersion\":1}}}}'\n\
IFS= read -r _\n\
printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":\"tachi-acp-2\",\"result\":{{\"sessionId\":\"s-1\",\"configOptions\":[{{\"id\":\"model\",\"category\":\"model\",\"currentValue\":\"grok-4.7\",\"options\":[{{\"value\":\"grok-4.7\"}}]}}]}}}}'\n\
IFS= read -r _\n\
printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":\"tachi-acp-3\",\"result\":{{\"configOptions\":[{{\"id\":\"model\",\"category\":\"model\",\"currentValue\":\"grok-4.7\",\"options\":[{{\"value\":\"grok-4.7\"}}]}}]}}}}'\n\
IFS= read -r _\n\
printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":\"tachi-acp-4\",\"result\":{{\"stopReason\":\"end_turn\",\"content\":[{{\"type\":\"text\",\"text\":\"done\"}}]}}}}'\n\
sleep 10\n"
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&adapter).unwrap().permissions();
        perms.set_mode(0o700);
        std::fs::set_permissions(&adapter, perms).unwrap();

        let workspace_canon = workspace.canonicalize().unwrap();
        let run_canon = run_dir.canonicalize().unwrap();
        let spec = super::NativeAcpRunSpec {
            managed: true,
            sandbox_cwd: Some(workspace_canon.clone()),
            sandbox_options: Default::default(),
            approval: None,
            mcp_servers: Vec::new(),
            command: "/bin/sh".into(),
            args: vec![adapter.canonicalize().unwrap().to_string_lossy().into_owned()],
            cwd: workspace_canon,
            cwd_authority: None,
            prompt: "check".into(),
            mode: super::NativeAcpRunMode::OneShot,
            permission_label: "server-read-only".into(),
            session: None,
            session_record_path: None,
            session_distill_path: None,
            metadata: json!({
                "profile_contract": {
                    "backend": "grok",
                    "dialect": "acp",
                    "model": "grok-4.7",
                    "writable": false,
                    "max_turns": 1
                }
            }),
            env: HashMap::from([(
                "GROK_HOME".into(),
                grok_home.canonicalize().unwrap().to_string_lossy().into_owned(),
            )]),
            env_remove: HashSet::new(),
        };

        let outcome = super::run_native_acp_dispatch_with_liveness(
            spec,
            &run_canon,
            &run_canon.join("trajectory.jsonl"),
            "exit-status-check",
            "grok",
            Duration::from_secs(10),
            false,
        )
        .await;

        if expect_ok {
            let res = outcome.result.expect("SIGTERM teardown of idle session server succeeds");
            assert_eq!(res.output, "done");
            assert_eq!(
                res.exit_code, None,
                "signal termination must not fabricate exit_code Some(0)"
            );
            assert!(res.runner_terminated_session);
        } else {
            let err = outcome
                .result
                .err()
                .expect("delayed non-zero exit after stdin close must fail closed");
            assert!(
                err.contains("exited with status Some(7)"),
                "expected delayed non-zero exit failure, got: {err}"
            );
        }
    }
}
