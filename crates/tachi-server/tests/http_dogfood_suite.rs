#![cfg(unix)]

mod common;

use std::{path::Path, process::Command};

fn linux_without_bubblewrap() -> bool {
    cfg!(target_os = "linux")
        && std::env::var_os("GITHUB_ACTIONS").is_none()
        && std::fs::symlink_metadata("/usr/bin/bwrap")
            .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
}

#[test]
fn packaged_native_staff_http_dogfood() {
    let scenario = if linux_without_bubblewrap() {
        "unavailable_native_staff_refuses_before_launch"
    } else {
        "native_session_controller_and_mailbox"
    };
    common::assert_dogfood_scenario(scenario);
}

#[test]
fn packaged_native_staff_adapter_http_dogfood() {
    if !linux_without_bubblewrap() {
        common::assert_dogfood_scenario("native_session_adapter_conformance");
    }
}

#[test]
fn packaged_native_staff_worker_http_dogfood() {
    if !linux_without_bubblewrap() {
        common::assert_dogfood_scenario("native_session_worker_boundaries");
    }
}

#[test]
fn packaged_shared_daemon_memory_and_binding_http_dogfood() {
    common::assert_dogfood_scenario(concat!(
        "capture_gate_warning_states_consequence,",
        "search_markdown_labels_scores_and_documents_the_order,",
        "global_library_rows_are_not_labeled_legacy,",
        "retired_ledger_snapshots_stay_out_of_default_recall,",
        "visible_memory_list_keeps_the_same_first_row_at_any_limit,",
        "synthetic_recall_is_opt_in_and_real_lessons_remain_visible,",
        "checkpoint_freshness_respects_agent_and_project,",
        "two_identities_contend_for_a_scope,",
        "native_eval_is_absent_from_agent_discovery_and_calls,",
        "repository_short_name_addresses_the_library,",
        "project_mailbox_delivers_at_a_host_turn_boundary,",
        "retired_tools_are_not_listed_or_callable",
    ));
}

#[test]
fn packaged_memory_release_comparison_ignores_fixture_randomness() {
    let binary = env!("CARGO_BIN_EXE_tachi-server");
    let scenarios = [
        "project_conversation_preserves_global_evidence",
        "history_evidence_round_trips_without_importing_conversations",
    ];
    let output = Command::new("python3")
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .args([
            "scripts/dogfood_e2e.py",
            "--tachi",
            binary,
            "--baseline",
            binary,
            "--only",
            &scenarios.join(","),
        ])
        .output()
        .expect("compare the same packaged binary across distinct fixture homes");
    let stdout = String::from_utf8_lossy(&output.stdout);
    // A failure shared by both runs can otherwise compare equal.
    assert!(
        output.status.success()
            && stdout.lines().last() == Some("0 fixed, 0 regressed")
            && !stdout.lines().any(|line| line.starts_with("FAIL "))
            && scenarios.iter().all(|name| {
                let marker = format!("SCENARIO {name} completed");
                stdout.lines().filter(|line| *line == marker).count() == 2
            }),
        "same-binary comparison failed: {}\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn packaged_engineering_checkpoint_scope() {
    let status = Command::new("python3")
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .args(["-m", "scripts.test_eng_checkpoint", "--require-binary"])
        .env("TACHI_BIN", env!("CARGO_BIN_EXE_tachi-server"))
        .status()
        .expect("run the checkpoint scope contracts against the packaged candidate");
    assert!(
        status.success(),
        "checkpoint scope contracts failed: {status}"
    );
}

#[test]
fn packaged_shared_daemon_lifecycle_and_eval_http_dogfood() {
    common::assert_dogfood_scenario(concat!(
        "retired_hub_mcp_proxy_and_virtual_capabilities_are_rejected,",
        "continuity_projection_retirement,",
        "pattern_review_points_to_a_callable_wiki_action,",
        "explicit_completion_closes_without_independent_review,",
        "recall_eval_receipts_bind_inputs_and_reject_drift,",
        "recall_eval_contracts_fail_closed_and_status_is_private",
    ));
}

#[test]
fn packaged_private_daemon_search_and_maintenance_http_dogfood() {
    common::assert_dogfood_scenario(concat!(
        "enrichment_failures_use_the_vector_coverage_cohort,",
        "missing_vectors_do_not_claim_enrichment_queue_depth,",
        "voyage_model_selection_reaches_memory_search_and_rerank,",
        "exact_ties_within_top_k_reach_the_reranker,",
        "maintenance_candidates_preserve_active_pinned_and_references",
    ));
}

#[test]
fn packaged_private_daemon_recovery_and_staff_http_dogfood() {
    let mut scenarios = vec![
        "first_build_run_returns_one_json_document",
        "interrupted_legacy_copy_refuses_then_recovers",
        "clean_clone_manifest_init_defers_plan_c_alias",
    ];
    if !linux_without_bubblewrap() {
        scenarios.extend([
            "lost_staff_start_response_recovers_original_run",
            "recalled_data_cannot_forge_worker_prompt_sections",
            "unavailable_native_staff_refuses_before_launch",
        ]);
    }
    common::assert_dogfood_scenario(&scenarios.join(","));
}
