use super::*;
#[test]
fn parse_session_capture_response_covers_supported_shapes() {
    let cases: [(&str, &str, &[&str]); 4] = [
        (
            "json array",
            r#"[{"text": "hello"}, {"text": "world"}]"#,
            &["hello", "world"],
        ),
        (
            "json code fence",
            "```json\n[{\"text\": \"hello\"}]\n```",
            &["hello"],
        ),
        (
            "reasoning prefix",
            "<think>reasoning that should not be parsed</think>\n[{\"text\": \"hello\"}]",
            &["hello"],
        ),
        (
            "empty drafts filtered",
            r#"[{"text": ""}, {"text": "valid"}]"#,
            &["valid"],
        ),
    ];

    for (name, raw, expected) in cases {
        let drafts = parse_session_capture_response(raw).unwrap();
        let texts: Vec<&str> = drafts.iter().map(|draft| draft.text.as_str()).collect();
        assert_eq!(texts, expected, "case `{name}`");
    }
}
#[test]
fn capture_session_params_accepts_string_messages() {
    let params: CaptureSessionParams = serde_json::from_value(json!({
        "conversation_id": "c",
        "turn_id": "t",
        "agent_id": "codex-smoke",
        "messages": ["raw user message"]
    }))
    .unwrap();

    assert_eq!(params.messages.len(), 1);
    assert_eq!(params.messages[0].role, "user");
    assert_eq!(params.messages[0].content, "raw user message");
}
