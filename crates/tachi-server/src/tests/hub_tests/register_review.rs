use super::*;

mod definition_validation;
mod skill_scan;

#[tokio::test]
async fn hub_register_refuses_retired_mcp_and_virtual_cap_types() {
    let server = make_server();
    for cap_type in ["mcp", "virtual"] {
        let definition = serde_json::json!({
            "transport": "stdio",
            "command": "docker",
            "args": ["--version"]
        })
        .to_string();
        let register_err = crate::hub_ops::handle_hub_register(
            &server,
            crate::tool_params::HubRegisterParams {
                id: format!("{cap_type}:retired"),
                cap_type: cap_type.to_string(),
                name: format!("retired {cap_type}"),
                description: String::new(),
                definition,
                version: 1,
                scope: "global".to_string(),
            },
        )
        .await
        .expect_err("retired cap_type must be refused at register");
        assert!(
            register_err.contains("retired"),
            "{cap_type}: register error must name the retirement: {register_err}"
        );
    }
}
