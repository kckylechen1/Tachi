use super::*;
use tachi_dispatch::{CODING_ARCHITECTURE_DECISION, SUPERPOWER_WRITING_PLANS};

use crate::test_support::NativeAdapterFixture;

fn staff_profile_request(profile: &str) -> tachi_params::StaffAssignmentRequest {
    let mut request = tachi_params::StaffAssignmentRequest::new(
        tachi_params::TachiDispatchReason::DurableCrossSession,
        "native profile resolution contract",
    );
    request.profile = Some(profile.into());
    request.issue_ref = Some("kckylechen1/tachi#194".into());
    request
}

/// Both entry points freeze the same native capabilities. Their explanatory
/// resolution text can differ; requested/planned/observed identity cannot.
#[test]
fn typed_staff_server_resolver_preserves_fixed_native_profile_semantics() {
    let _guard = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _adapters = NativeAdapterFixture::new();
    let supported = tachi_dispatch::native_sandbox_available();
    if !supported {
        eprintln!("native sandbox unavailable: this host exercises explicit Staff refusal, not successful native admission");
    }
    let temp_home = tempfile::tempdir().unwrap();
    let _tachi_home = crate::test_support::EnvRestore::set_path("TACHI_HOME", temp_home.path());
    let server = crate::staffing_ops::tests::test_server();
    for (name, worker) in [
        ("codex_sol_review", Some("codex")),
        ("codex_sol_research", Some("codex")),
        ("codex_astra_review", None),
        ("codex_terra_write", Some("codex")),
        ("opencode_sol_review", Some("opencode")),
        ("opencode_astra_review", None),
        ("opencode_terra_write", Some("opencode")),
        ("grok_review", Some("grok")),
        ("grok_write", None),
    ] {
        let mut flat = params();
        flat.profile = Some(name.into());
        flat.agent = worker.map(str::to_string);
        let flat_resolved =
            resolve_and_apply_dispatch_profile_for_server(&server, &mut flat).unwrap();
        let mut staff = staff_profile_request(name);
        staff.worker = worker.map(str::to_string);
        let typed = crate::dispatch_profile::resolve_and_apply_staff_assignment_profile_for_server(
            &server, &mut staff,
        );
        if !supported {
            assert!(
                typed.unwrap_err().contains("unavailable"),
                "host must refuse rather than invent native confinement"
            );
            continue;
        }
        let typed = typed.unwrap_or_else(|error| panic!("{name}: typed resolver: {error}"));
        assert_eq!(
            typed.selected_profile, flat_resolved.selected_profile,
            "{name}: profile"
        );
        assert_eq!(typed.agent, flat_resolved.agent, "{name}: fixed backend");
        assert_eq!(staff.stage, flat.stage, "{name}: fixed stage");
        assert_eq!(
            typed.selected_model, flat_resolved.selected_model,
            "{name}: exact requested model"
        );
        assert_eq!(
            serde_json::to_value(&typed.mcp_access).unwrap(),
            serde_json::to_value(&flat_resolved.mcp_access).unwrap(),
            "{name}: MCP/tools"
        );
        assert_eq!(
            typed.credential_profiles, flat_resolved.credential_profiles,
            "{name}: credentials"
        );
        assert_eq!(
            typed.required_skills, flat_resolved.required_skills,
            "{name}: skills"
        );
        assert_eq!(
            typed.tool_profile, flat_resolved.tool_profile,
            "{name}: tool profile"
        );
        assert_eq!(
            typed.launch_command, flat_resolved.launch_command,
            "{name}: native invocation defaults"
        );
        assert_eq!(
            typed.evidence_required, flat_resolved.evidence_required,
            "{name}: evidence"
        );
        assert_eq!(
            typed.fallback_chain, flat_resolved.fallback_chain,
            "{name}: fallback"
        );
        assert!(typed.fallback_chain.is_empty());
        assert_eq!(typed.harness_transport.as_deref(), Some("acp_native"));
        let contract = tachi_dispatch::native_session_profile(name).unwrap();
        assert_eq!(flat.max_turns, Some(contract.max_turns));
        assert_eq!(
            typed.identity_receipt.contract_id,
            flat_resolved.identity_receipt.contract_id
        );
        assert_eq!(
            typed.identity_receipt.cross_lineage_authorized,
            flat_resolved.identity_receipt.cross_lineage_authorized
        );
        assert!(!typed.identity_receipt.cross_lineage_authorized);
        assert_eq!(
            typed.identity_receipt.observed.acknowledgement,
            tachi_dispatch::DispatchAcknowledgement::Unconfirmed
        );
        assert!(typed.identity_receipt.resolution_reason.contains(name));
        assert!(flat_resolved
            .identity_receipt
            .resolution_reason
            .contains(name));
        assert_eq!(
            typed.identity_receipt.requested, flat_resolved.identity_receipt.requested,
            "{name}: requested identity"
        );
        assert_eq!(
            typed.identity_receipt.planned, flat_resolved.identity_receipt.planned,
            "{name}: planned identity"
        );
        assert_eq!(
            typed.identity_receipt.observed, flat_resolved.identity_receipt.observed,
            "{name}: observed identity"
        );
    }
    let mut unknown = staff_profile_request("not-a-profile");
    let error = crate::dispatch_profile::resolve_and_apply_staff_assignment_profile_for_server(
        &server,
        &mut unknown,
    )
    .unwrap_err();
    assert!(
        error.contains("Unknown") || error.contains("unknown"),
        "{error}"
    );
}

#[test]
fn retired_profiles_refuse_in_both_resolvers_without_selecting_replacements() {
    let _guard = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let server = crate::staffing_ops::tests::test_server();
    for (retired, replacement) in [
        ("codex_53_fast", "codex_sol_review"),
        ("codex_55_review", "codex_astra_review"),
        ("opencode_builder", "opencode_terra_write"),
    ] {
        assert!(resolve_dispatch_profile(retired).is_none());
        let mut flat = params();
        flat.profile = Some(retired.into());
        let error = resolve_and_apply_dispatch_profile_for_server(&server, &mut flat).unwrap_err();
        assert!(
            error.contains("retired") && error.contains(replacement),
            "{error}"
        );
        assert_eq!(flat.profile.as_deref(), Some(retired));
        let mut staff = staff_profile_request(retired);
        let error = crate::dispatch_profile::resolve_and_apply_staff_assignment_profile_for_server(
            &server, &mut staff,
        )
        .unwrap_err();
        assert!(
            error.contains("retired") && error.contains(replacement),
            "{error}"
        );
        assert_eq!(staff.profile.as_deref(), Some(retired));
    }
}

#[test]
fn native_profiles_reject_worker_and_stage_overrides() {
    for (worker, stage) in [(Some("claude"), None), (None, Some("execute"))] {
        let mut flat = params();
        flat.profile = Some("codex_sol_review".into());
        flat.agent = worker.map(str::to_string);
        flat.stage = stage.map(str::to_string);
        assert!(resolve_and_apply_dispatch_profile(&mut flat).is_err());
        let mut staff = staff_profile_request("codex_sol_review");
        staff.worker = worker.map(str::to_string);
        staff.stage = stage.map(str::to_string);
        let error = tachi_dispatch::resolve_and_apply_staff_assignment_profile(
            &mut staff,
            |_| Ok(Vec::new()),
            |_| Ok(Vec::new()),
            |_| panic!("native cannot probe legacy serve"),
        )
        .unwrap_err();
        assert!(
            error.contains("override") || error.contains("stage"),
            "{error}"
        );
    }
}

#[test]
fn legacy_operator_alias_does_not_grant_native_staff_admission() {
    let _guard = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let mut flat = params();
    flat.profile = Some("glm_51_impl".into());
    let resolved = resolve_and_apply_dispatch_profile(&mut flat).unwrap();
    assert_eq!(resolved.selected_profile.as_deref(), Some("glm_impl"));
    let mut staff = staff_profile_request("glm_51_impl");
    let error = tachi_dispatch::resolve_and_apply_staff_assignment_profile(
        &mut staff,
        |_| Ok(Vec::new()),
        |_| Ok(Vec::new()),
        |_| false,
    )
    .unwrap_err();
    assert!(
        error.contains("no admitted native Staff Session"),
        "{error}"
    );
}

#[test]
fn dispatch_profile_selects_backend_and_mcp_contract() {
    let mut params = params();
    let resolved = resolve_and_apply_dispatch_profile(&mut params).unwrap();
    assert_eq!(params.agent.as_deref(), Some("claude"));
    assert_eq!(params.stage.as_deref(), Some("plan"));
    assert_eq!(params.tool_profile.as_deref(), Some("delegate"));
    assert_eq!(params.inject_tachi_mcp, Some(true));
    assert_eq!(resolved.selected_profile.as_deref(), Some("claude_plan"));
    assert_eq!(resolved.mcp_access.github_read, Some(true));
    assert_eq!(
        resolved.mcp_access.issue_refs,
        vec!["kckylechen1/tachi#194".to_string()]
    );
    assert!(params
        .skills
        .iter()
        .any(|skill| skill == SUPERPOWER_WRITING_PLANS));
    assert!(params
        .skills
        .iter()
        .any(|skill| skill == CODING_ARCHITECTURE_DECISION));
    assert_eq!(
        tachi_dispatch::profile_skill_loadout_json(
            resolve_dispatch_profile("claude_plan").unwrap()
        )["passive_traits"][0],
        json!("plan_before_execute")
    );
    let profile_payload = profile_json(resolve_dispatch_profile("claude_plan").unwrap());
    assert_eq!(profile_payload["card_archetype"], json!("raven"));
    assert_eq!(
        profile_json(resolve_dispatch_profile("glm_51_impl").unwrap())["card_archetype"],
        json!("scv")
    );
    assert_eq!(
        profile_json(resolve_dispatch_profile("deepseek_explore").unwrap())["card_archetype"],
        json!("poke")
    );
    // #1690 slice B: the MBIT/card-personality projection is retired end-to-end —
    // the card assembly keeps the static top-level content (card_archetype,
    // weak_against, skill_loadout, evidence_contract) and no mbit_card mirror.
    assert!(
        profile_payload.get("mbit_card").is_none(),
        "profile card must not carry the retired mbit_card: {profile_payload}"
    );
}

#[test]
fn dispatch_profile_treats_blank_agent_as_missing() {
    let mut params = params();
    params.agent = Some("   ".to_string());
    let resolved = resolve_and_apply_dispatch_profile(&mut params).unwrap();
    assert_eq!(params.agent.as_deref(), Some("claude"));
    assert_eq!(resolved.agent, "claude");
}

#[test]
fn native_profile_uses_private_provider_auth_without_legacy_bulk_credentials() {
    let mut params = params();
    params.profile = Some("opencode_terra_write".to_string());
    params.issue_ref = None;
    let resolved = resolve_and_apply_dispatch_profile(&mut params).unwrap();
    assert_eq!(params.agent.as_deref(), Some("opencode"));
    assert_eq!(resolved.agent, "opencode");
    assert_eq!(resolved.host_adapter.as_deref(), Some("opencode"));
    assert_eq!(params.stage.as_deref(), Some("execute"));
    assert!(params.credential_profiles.is_empty());
    assert!(resolved.credential_profiles.is_empty());
    let profile = profile_json(resolve_dispatch_profile("opencode_terra_write").unwrap());
    assert_eq!(profile["credential_profiles"], json!([]));
    assert_eq!(
        profile["native_session"]["credentials_policy"],
        json!("provider_auth_snapshot")
    );
    assert_eq!(profile["backend"], json!("opencode"));
    assert_eq!(profile["host_adapter"], json!("opencode"));
    assert_eq!(params.harness_transport.as_deref(), Some("acp_native"));
}

#[test]
fn review_stage_profiles_resolve_with_review_evidence_contract() {
    // #1690 C3: the auto_capability_bundle defaulting this test used to guard
    // (#457) is retired end-to-end. What survives is the review profile
    // resolution itself: codex_astra_review resolves with its review-stage
    // evidence contract and no skill-intelligence projection.
    let mut review_params = params();
    review_params.profile = Some("codex_astra_review".to_string());
    review_params.stage = None;
    let resolved_review = resolve_and_apply_dispatch_profile(&mut review_params).unwrap();
    assert_eq!(
        resolved_review.selected_profile.as_deref(),
        Some("codex_astra_review")
    );
    assert_eq!(
        resolved_review.evidence_required,
        vec![
            "findings_by_severity".to_string(),
            "file_refs".to_string(),
            "verification_advice".to_string()
        ]
    );
    assert!(resolved_review
        .route_explanation
        .iter()
        .any(|line| line.contains("selected DispatchProfile 'codex_astra_review'")));

    let mut execute_params = params();
    execute_params.profile = Some("codex_terra_write".to_string());
    execute_params.stage = None;
    let resolved_execute = resolve_and_apply_dispatch_profile(&mut execute_params).unwrap();
    assert_eq!(
        resolved_execute.selected_profile.as_deref(),
        Some("codex_terra_write")
    );
    assert_eq!(
        resolved_execute.evidence_required,
        vec![
            "summary".to_string(),
            "tests_run".to_string(),
            "files_changed".to_string()
        ]
    );
}

#[test]
fn native_profile_refuses_explicit_credential_expansion() {
    let mut params = params();
    params.profile = Some("opencode_terra_write".to_string());
    params.credential_profiles = vec!["extra_project_secret".to_string()];
    let error = resolve_and_apply_dispatch_profile(&mut params).unwrap_err();
    assert!(error.contains("credentials"), "{error}");
    assert!(error.contains("remove launch overrides"), "{error}");
    assert_eq!(params.credential_profiles, vec!["extra_project_secret"]);
    assert_eq!(params.profile.as_deref(), Some("opencode_terra_write"));
}

#[test]
fn dispatch_profile_writes_fallback_mcp_access_back_to_params() {
    let mut params = params();
    params.profile = None;
    params.agent = Some("claude".to_string());
    params.inject_tachi_mcp = Some(true);
    params.allowed_mcp_servers = vec!["github".to_string()];
    let resolved = resolve_and_apply_dispatch_profile(&mut params).unwrap();

    assert_eq!(
        params
            .mcp_access
            .as_ref()
            .map(|access| access.allowed_mcp_servers.as_slice()),
        Some(&["github".to_string()][..])
    );
    assert_eq!(
        resolved.mcp_access.allowed_mcp_servers,
        vec!["github".to_string()]
    );
}

#[test]
fn legacy_operator_agent_override_remains_outside_native_staff() {
    let mut params = params();
    params.agent = Some("codex".to_string());
    let resolved = resolve_and_apply_dispatch_profile(&mut params).unwrap();
    assert_eq!(resolved.agent, "codex");
    assert!(resolved
        .route_explanation
        .iter()
        .any(|line| line.contains("overrides profile backend")));
}

#[test]
fn custom_profile_populates_opencode_command() {
    let mut params = params();
    params.profile = Some("deepseek_explore".to_string());
    params.harness_transport = Some("opencode_cli".to_string());
    let resolved = resolve_and_apply_dispatch_profile(&mut params).unwrap();

    assert_eq!(resolved.agent, "custom");
    assert_eq!(
        params.command,
        vec![
            "opencode".to_string(),
            "--standalone".to_string(),
            "run".to_string(),
            "--model".to_string(),
            "deepseek/deepseek-flash".to_string()
        ]
    );
    assert!(resolved
        .route_explanation
        .iter()
        .any(|line| line.contains("OpenCode CLI transport")));
}

#[test]
fn kimi_ux_profile_is_registered_as_read_only_experience_reviewer() {
    let profile = resolve_dispatch_profile("kimi_ux").expect("kimi_ux profile");
    assert_eq!(profile.backend, "kimi");
    assert_eq!(profile.role, "ux_researcher");
    assert!(!profile.write_actions);
    assert!(profile
        .evidence_required
        .iter()
        .any(|item| item == &"ux_findings"));
    assert!(profile
        .strong_against
        .iter()
        .any(|item| item == &"tool_surface_friction"));
}

#[test]
fn staff_json_reloads_per_start_and_cards_surface_configured_default() {
    let _guard = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _adapters = NativeAdapterFixture::new();
    if !tachi_dispatch::native_sandbox_available() {
        return;
    }
    let temp_home = tempfile::tempdir().unwrap();
    let _tachi_home = crate::test_support::EnvRestore::set_path("TACHI_HOME", temp_home.path());
    let server = crate::staffing_ops::tests::test_server();
    assert_eq!(server.tachi_home_dir(), temp_home.path());
    let staff_json = server.tachi_home_dir().join("staff.json");
    std::fs::write(
        &staff_json,
        serde_json::to_vec(&serde_json::json!({
            "opencode": {"providers": ["openai", "deepseek", "zhipuai-coding-plan"]},
            "seats": {"opencode_review": {"default_model": "deepseek/deepseek-flash"}}
        }))
        .unwrap(),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staff_json, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    let mut req = staff_profile_request("opencode_review");
    let resolved =
        resolve_and_apply_staff_assignment_profile_for_server(&server, &mut req).unwrap();
    assert_eq!(
        resolved.selected_model.as_deref(),
        Some("deepseek/deepseek-flash")
    );

    let mut req_override =
        staff_profile_request("opencode_review").with_model("zhipuai-coding-plan/glm-5.3");
    let resolved_override =
        resolve_and_apply_staff_assignment_profile_for_server(&server, &mut req_override).unwrap();
    assert_eq!(
        resolved_override.selected_model.as_deref(),
        Some("zhipuai-coding-plan/glm-5.3")
    );

    let catalog = dispatch_profiles_json_for_server(&server, false).unwrap();
    let row = catalog["dispatch_profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "opencode_review")
        .expect("opencode_review listed");
    assert_eq!(row["model"], json!("deepseek/deepseek-flash"));
}

#[test]
fn invalid_staff_json_isolates_opencode_without_breaking_codex_or_catalog() {
    let _guard = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _adapters = NativeAdapterFixture::new();
    if !tachi_dispatch::native_sandbox_available() {
        return;
    }
    let temp_home = tempfile::tempdir().unwrap();
    let _tachi_home = crate::test_support::EnvRestore::set_path("TACHI_HOME", temp_home.path());
    let server = crate::staffing_ops::tests::test_server();
    assert_eq!(server.tachi_home_dir(), temp_home.path());
    let staff_json = temp_home.path().join("staff.json");
    std::fs::write(
        &staff_json,
        serde_json::to_vec(&serde_json::json!({
            "opencode": {"providers": ["openai"]},
            "seats": {"opencode_review": {"default_model": "deepseek/deepseek-flash"}}
        }))
        .unwrap(),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staff_json, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    let mut codex_req = staff_profile_request("codex_sol_review");
    assert!(
        resolve_and_apply_staff_assignment_profile_for_server(&server, &mut codex_req).is_ok(),
        "Codex start must remain available when OpenCode staff.json is invalid"
    );

    let catalog = dispatch_profiles_json_for_server(&server, false)
        .expect("profile discovery must survive broken OpenCode staff.json");
    assert!(catalog["staff_config_error"]
        .as_str()
        .is_some_and(|err| err.contains("opencode.providers")));
    let opencode_row = catalog["dispatch_profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "opencode_review")
        .expect("opencode_review listed with error note");
    assert!(opencode_row["staff_config_error"]
        .as_str()
        .is_some_and(|err| err.contains("opencode.providers")));

    let mut opencode_req = staff_profile_request("opencode_review");
    let err = resolve_and_apply_staff_assignment_profile_for_server(&server, &mut opencode_req)
        .unwrap_err();
    assert!(err.contains("opencode.providers"), "{err}");
}

/// The route projection scores every seat under its effective model. An
/// OpenCode native seat takes that model from `staff.json`; when the file
/// cannot be trusted the seat has none, and it used to fall back to the
/// built-in one and stay recommendable.
#[cfg(unix)]
#[test]
fn untrusted_staff_json_removes_opencode_native_seats_from_the_route_projection() {
    use crate::test_support::EnvRestore;

    let _guard = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let available = ["opencode_review", "codex_sol_review"].map(String::from);
    let risk = tachi_dispatch::DispatchRisk {
        task_type: "review_request".to_string(),
        risk: "medium".to_string(),
        reasons: Vec::new(),
        required_profiles: Vec::new(),
        blocked_profiles: Vec::new(),
    };
    let codex = tachi_dispatch::resolve_dispatch_profile("codex_sol_review").unwrap();
    let project = |server: &crate::MemoryServer| {
        crate::agent_eval::projection::resolve_route_evidence(server, &risk, &available, 50, 7)
            .unwrap()
    };
    let write_staff_json = |server: &crate::MemoryServer, body: &str, mode: u32| {
        use std::os::unix::fs::PermissionsExt;
        let path = server.tachi_home_dir().join("staff.json");
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    };

    for (label, body, mode, expected_error) in [
        // A permission violation.
        (
            "group-writable file",
            r#"{"seats":{"opencode_review":{"default_model":"deepseek/deepseek-flash"}}}"#,
            0o660,
            "group- or world-writable",
        ),
        // A trusted file whose content is refused.
        (
            "provider outside the allowlist",
            r#"{"opencode":{"providers":["openai"]},"seats":{"opencode_review":{"default_model":"deepseek/deepseek-flash"}}}"#,
            0o600,
            "opencode.providers",
        ),
    ] {
        let temp_home = tempfile::tempdir().unwrap();
        let _tachi_home = EnvRestore::set_path("TACHI_HOME", temp_home.path());
        let server = crate::staffing_ops::tests::test_server();
        assert_eq!(server.tachi_home_dir(), temp_home.path());
        write_staff_json(&server, body, mode);

        let evidence = project(&server);
        assert!(
            evidence
                .gates
                .eligible
                .contains(&"codex_sol_review".to_string()),
            "{label}: a seat the staff configuration does not decide stays eligible"
        );
        assert!(
            !evidence
                .gates
                .eligible
                .iter()
                .any(|name| name == "opencode_review"),
            "{label}: the OpenCode native seat is not scored under a built-in model"
        );
        assert!(
            evidence.gates.excluded.contains(&(
                "opencode_review".to_string(),
                crate::agent_eval::projection::REASON_STAFF_CONFIG_NOT_TRUSTED
            )),
            "{label}: the exclusion names its reason: {:?}",
            evidence.gates.excluded
        );
        assert!(
            evidence
                .gates
                .notes
                .iter()
                .any(|note| note.contains(expected_error)),
            "{label}: the load error is reported: {:?}",
            evidence.gates.notes
        );
        assert!(!evidence.current_models.contains_key("opencode_review"));
        assert_eq!(
            evidence.current_models.get("codex_sol_review"),
            tachi_dispatch::profile_resolved_model(codex).as_ref(),
            "{label}: the Codex seat keeps its own model"
        );
    }

    // A trusted file keeps the seat, under the configured model.
    let temp_home = tempfile::tempdir().unwrap();
    let _tachi_home = EnvRestore::set_path("TACHI_HOME", temp_home.path());
    let server = crate::staffing_ops::tests::test_server();
    write_staff_json(
        &server,
        r#"{"opencode":{"providers":["deepseek"]},"seats":{"opencode_review":{"default_model":"deepseek/deepseek-flash"}}}"#,
        0o600,
    );
    let evidence = project(&server);
    assert!(evidence
        .gates
        .eligible
        .contains(&"opencode_review".to_string()));
    assert_eq!(
        evidence.current_models.get("opencode_review").unwrap(),
        "deepseek/deepseek-flash"
    );
}
