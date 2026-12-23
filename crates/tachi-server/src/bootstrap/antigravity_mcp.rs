//! Antigravity's MCP binding: where the active `mcp_config.json` lives and
//! what its `mcpServers.tachi` entry binds a session to. One rule for
//! `tachi setup` and `tachi harness status --host antigravity`; each surface
//! maps the state to its own wording. Malformed JSON stays with the callers
//! because they report it differently.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// Known config locations, most specific first.
const CONFIG_PATHS: &[&str] = &[
    ".gemini/config/mcp_config.json",
    ".gemini/antigravity/mcp_config.json",
];

/// The config Antigravity reads: the first location that exists in any form.
/// A dangling symlink is returned rather than skipped, so an unreadable
/// config gets reported instead of falling through to the fallback.
pub(super) fn active_config_path(home: &Path) -> Option<PathBuf> {
    CONFIG_PATHS
        .iter()
        .map(|relative| home.join(relative))
        .find(|path| std::fs::symlink_metadata(path).is_ok())
}

/// Read a config file. Only a regular file is read: opening a FIFO or a
/// socket waits for a peer, so anything but a readable regular file (a
/// dangling symlink included) is an error the caller reports as unreadable.
pub(super) fn read(path: &Path) -> std::io::Result<String> {
    if !std::fs::metadata(path)?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    std::fs::read_to_string(path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum McpBindingState {
    /// No `mcpServers.tachi` object.
    MissingEntry,
    /// Switched off through `disabled: true` or `enabled: false`.
    Disabled,
    /// `x-tachi-workspace-root` is still a `${…}` placeholder.
    UnexpandedPlaceholder,
    /// A literal `x-tachi-workspace-root` or `x-tachi-project`.
    WorkspaceBound,
    /// Only `x-tachi-agent-identity`: sessions start unbound and take a
    /// project per call.
    IdentityOnly,
    /// Neither a workspace binding nor an agent identity.
    Unbound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct McpBinding {
    pub state: McpBindingState,
    /// `x-tachi-agent-identity` is set, whatever the state.
    pub identity: bool,
    /// `x-tachi-client` is set: the entry was written for Tachi even when it
    /// binds nothing.
    pub client: bool,
}

/// Classify a parsed config. Header names match case-insensitively and blank
/// values count as absent.
pub(super) fn classify(config: &Value) -> McpBinding {
    let mut binding = McpBinding {
        state: McpBindingState::MissingEntry,
        identity: false,
        client: false,
    };
    let Some(entry) = config
        .get("mcpServers")
        .and_then(Value::as_object)
        .and_then(|servers| servers.get("tachi"))
        .and_then(Value::as_object)
    else {
        return binding;
    };
    if entry.get("disabled").and_then(Value::as_bool) == Some(true)
        || entry.get("enabled").and_then(Value::as_bool) == Some(false)
    {
        binding.state = McpBindingState::Disabled;
        return binding;
    }

    let mut headers = HashMap::new();
    if let Some(raw_headers) = entry.get("headers").and_then(Value::as_object) {
        for (name, value) in raw_headers {
            if let Some(value) = value.as_str().map(str::trim).filter(|v| !v.is_empty()) {
                headers.insert(name.to_ascii_lowercase(), value);
            }
        }
    }
    let workspace = headers.get("x-tachi-workspace-root");
    binding.identity = headers.contains_key("x-tachi-agent-identity");
    binding.client = headers.contains_key("x-tachi-client");
    binding.state = if workspace.is_some_and(|value| value.contains("${")) {
        McpBindingState::UnexpandedPlaceholder
    } else if workspace.is_some() || headers.contains_key("x-tachi-project") {
        McpBindingState::WorkspaceBound
    } else if binding.identity {
        McpBindingState::IdentityOnly
    } else {
        McpBindingState::Unbound
    };
    binding
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn binding(value: Value) -> McpBinding {
        classify(&value)
    }

    fn entry(headers: Value) -> Value {
        json!({ "mcpServers": { "tachi": { "headers": headers } } })
    }

    #[test]
    fn classifies_tachi_entry_from_effective_headers() {
        assert_eq!(binding(json!({})).state, McpBindingState::MissingEntry);
        assert_eq!(
            binding(json!({ "mcpServers": { "tachi": "stdio" } })).state,
            McpBindingState::MissingEntry
        );
        // Blank values count as absent.
        assert_eq!(
            binding(entry(json!({ "x-tachi-workspace-root": "  " }))).state,
            McpBindingState::Unbound
        );
        assert_eq!(
            binding(entry(json!({ "x-tachi-client": "antigravity" }))).state,
            McpBindingState::Unbound
        );
        assert_eq!(
            binding(entry(json!({ "x-tachi-agent-identity": "antigravity" }))).state,
            McpBindingState::IdentityOnly
        );
        assert_eq!(
            binding(entry(json!({ "X-Tachi-Workspace-Root": " /work/repo " }))).state,
            McpBindingState::WorkspaceBound
        );
        assert_eq!(
            binding(entry(json!({ "x-tachi-project": "repo" }))).state,
            McpBindingState::WorkspaceBound
        );
        // A placeholder is never a binding.
        assert_eq!(
            binding(entry(
                json!({ "x-tachi-workspace-root": "${WORKSPACE_ROOT}" })
            ))
            .state,
            McpBindingState::UnexpandedPlaceholder
        );
    }

    #[test]
    fn reports_which_binding_headers_the_entry_carries() {
        assert_eq!(
            binding(entry(json!({
                "X-Tachi-Agent-Identity": "antigravity",
                "x-tachi-client": "antigravity"
            }))),
            McpBinding {
                state: McpBindingState::IdentityOnly,
                identity: true,
                client: true
            }
        );
        // The identity header still counts alongside an unexpanded placeholder.
        assert_eq!(
            binding(entry(json!({
                "x-tachi-workspace-root": "${WORKSPACE_ROOT}",
                "x-tachi-agent-identity": "antigravity"
            }))),
            McpBinding {
                state: McpBindingState::UnexpandedPlaceholder,
                identity: true,
                client: false
            }
        );
        assert_eq!(
            binding(entry(json!({ "x-tachi-client": "antigravity" }))),
            McpBinding {
                state: McpBindingState::Unbound,
                identity: false,
                client: true
            }
        );
    }

    #[test]
    fn switched_off_entry_is_disabled_whichever_key_says_so() {
        for switch in [json!({ "disabled": true }), json!({ "enabled": false })] {
            let mut tachi = json!({ "headers": { "x-tachi-workspace-root": "/work/repo" } });
            for (key, value) in switch.as_object().unwrap() {
                tachi[key] = value.clone();
            }
            assert_eq!(
                binding(json!({ "mcpServers": { "tachi": tachi } })).state,
                McpBindingState::Disabled
            );
        }
        assert_eq!(
            binding(json!({ "mcpServers": { "tachi": { "enabled": true } } })).state,
            McpBindingState::Unbound
        );
    }

    #[cfg(unix)]
    #[test]
    fn active_config_is_the_first_location_that_exists_in_any_form() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        std::fs::create_dir_all(home.join(".gemini").join("antigravity")).unwrap();
        assert_eq!(active_config_path(home), None);

        let fallback = home
            .join(".gemini")
            .join("antigravity")
            .join("mcp_config.json");
        std::fs::write(&fallback, "{}").unwrap();
        assert_eq!(active_config_path(home), Some(fallback));

        // A dangling primary link is still the config Antigravity tries to read.
        let primary = home.join(".gemini").join("config").join("mcp_config.json");
        std::fs::create_dir_all(primary.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(home.join("nowhere.json"), &primary).unwrap();
        assert_eq!(active_config_path(home), Some(primary));
    }
}
