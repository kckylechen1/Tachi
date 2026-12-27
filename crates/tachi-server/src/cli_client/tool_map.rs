//! Legacy CLI/MCP tool-name remapping for daemon forwarding.

fn with_action(
    mut args: serde_json::Map<String, serde_json::Value>,
    action: &str,
) -> serde_json::Map<String, serde_json::Value> {
    args.insert("action".into(), serde_json::json!(action));
    args
}

pub(super) fn remap_daemon_tool(
    tool_name: &str,
    mut args: serde_json::Map<String, serde_json::Value>,
) -> (String, serde_json::Map<String, serde_json::Value>) {
    match tool_name {
        "extract_facts" => ("tachi_memory".into(), with_action(args, "extract_facts")),
        "save_memory" => ("tachi_memory".into(), with_action(args, "save")),
        "remember" => {
            if let Some(tags) = args.remove("tags") {
                args.entry("keywords").or_insert(tags);
            }
            if args.get("path").is_none_or(serde_json::Value::is_null) {
                let date = memcore::time_compat::date_only(jiff::Timestamp::now());
                args.insert("path".into(), serde_json::json!(format!("/notes/{date}")));
            }
            if args
                .get("importance")
                .is_none_or(serde_json::Value::is_null)
            {
                args.insert("importance".into(), serde_json::json!(0.6));
            }
            ("tachi_memory".into(), with_action(args, "save"))
        }
        "search_memory" => ("tachi_memory".into(), with_action(args, "search")),
        "get_memory" => ("tachi_memory".into(), with_action(args, "get")),
        "tachi_wiki_search" => ("tachi_wiki".into(), with_action(args, "search")),
        "tachi_wiki_write" => ("tachi_wiki".into(), with_action(args, "write")),
        other => (other.to_string(), args),
    }
}

#[cfg(test)]
mod tests {
    use super::remap_daemon_tool;
    use serde_json::{json, Map};

    #[test]
    fn remember_remap_preserves_tags_references_and_note_defaults() {
        let mut args = Map::new();
        args.insert("text".into(), json!("decision note"));
        args.insert("tags".into(), json!(["rust", "cli"]));
        args.insert("references".into(), json!(["owner/repo#42"]));

        let (tool, mapped) = remap_daemon_tool("remember", args);
        assert_eq!(tool, "tachi_memory");
        assert_eq!(mapped["action"], json!("save"));
        assert_eq!(mapped["keywords"], json!(["rust", "cli"]));
        assert!(mapped.get("tags").is_none());
        assert_eq!(mapped["references"], json!(["owner/repo#42"]));
        assert_eq!(mapped["importance"], json!(0.6));
        let path = mapped["path"].as_str().expect("default path");
        assert!(path.starts_with("/notes/"), "unexpected path: {path}");
    }

    #[test]
    fn remember_remap_preserves_explicit_caller_fields() {
        let mut args = Map::new();
        args.insert("text".into(), json!("decision note"));
        args.insert("tags".into(), json!(["from-tags"]));
        args.insert("keywords".into(), json!(["from-keywords"]));
        args.insert("path".into(), json!("/project/decisions"));
        args.insert("importance".into(), json!(0.9));

        let (_, mapped) = remap_daemon_tool("remember", args);
        assert_eq!(mapped["keywords"], json!(["from-keywords"]));
        assert!(mapped.get("tags").is_none());
        assert_eq!(mapped["path"], json!("/project/decisions"));
        assert_eq!(mapped["importance"], json!(0.9));
    }
}
