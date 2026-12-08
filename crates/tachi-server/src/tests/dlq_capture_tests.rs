use super::{call_tool_on_server, make_server};
use serde_json::json;

fn dlq_capture_refusal_events(server: &crate::MemoryServer) -> Vec<memcore::TachiEventRecord> {
    server
        .with_global_store(|store| {
            store
                .list_tachi_events(&memcore::TachiEventQuery {
                    event_type: Some("dlq_capture_refused".to_string()),
                    limit: 100,
                    ..memcore::TachiEventQuery::default()
                })
                .map_err(|error| error.to_string())
        })
        .expect("query DLQ refusal lifecycle events")
}

#[tokio::test]
async fn f1098_call_tool_emits_one_loud_signal_for_each_refused_dlq_capture() {
    let server = make_server();
    server.set_tool_profile(Some(tachi_hub::ToolProfile::admin()));

    crate::utils::lock_or_recover(&server.tool_discovery.skill_tools, "skill_tools").insert(
        "newly_registered_mutation".to_string(),
        "skill:test".to_string(),
    );

    let cases = [(
        "newly_registered_mutation",
        None,
        rmcp::model::ErrorCode::INTERNAL_ERROR,
        "Skill 'skill:test' not found in Hub",
        None,
    )];

    for (tool_name, arguments, expected_code, expected_message, expected_action) in cases {
        let err = call_tool_on_server(server.clone(), tool_name, arguments)
            .await
            .expect_err("injected production-boundary call must fail");
        assert_eq!(err.code, expected_code, "original error code changed");
        assert!(
            err.message.contains(expected_message),
            "original error message changed for {tool_name}: {}",
            err.message
        );
        assert_eq!(
            err.data, None,
            "durable refusal signaling must not rewrite the original error data"
        );
        assert!(
            server.dead_letters_lock().is_empty(),
            "refused {tool_name} failure must not be enqueued"
        );

        let matching: Vec<_> = dlq_capture_refusal_events(&server)
            .into_iter()
            .filter(|event| event.payload["tool_name"] == tool_name)
            .collect();
        assert_eq!(
            matching.len(),
            1,
            "{tool_name} must emit exactly one dlq_capture_refused signal"
        );
        assert_eq!(
            matching[0].payload["action"].as_str(),
            expected_action,
            "refusal signal must preserve the routed action"
        );
        assert_eq!(
            matching[0].payload["reason"],
            "default_deny_no_explicit_safe_replay_authority"
        );
    }

    // Retired-proxy zombie names never reach dispatch: they return the
    // unknown-tool result, enqueue nothing, and emit no refusal signal.
    let zombie_args = serde_json::Map::from_iter([("action".to_string(), json!("save"))]);
    for tool_name in ["remote__unclassified", "remote__tachi_memory"] {
        let result = call_tool_on_server(server.clone(), tool_name, Some(zombie_args.clone()))
            .await
            .expect("zombie route should yield a tool result");
        assert_eq!(
            result.is_error,
            Some(true),
            "zombie route {tool_name} must be an error result"
        );
        assert!(
            server.dead_letters_lock().is_empty(),
            "zombie {tool_name} failure must not be enqueued"
        );
        let matching: Vec<_> = dlq_capture_refusal_events(&server)
            .into_iter()
            .filter(|event| event.payload["tool_name"] == tool_name)
            .collect();
        assert!(
            matching.is_empty(),
            "zombie {tool_name} never reaches dispatch, so no refusal signal may fire"
        );
    }

    let safe_args = serde_json::Map::from_iter([("action".to_string(), json!("metrics"))]);
    assert!(
        crate::shared_defs::should_enqueue_dlq("tachi_event", Some(&safe_args), false),
        "known safe read admission must remain unchanged"
    );
}
