use super::protocol_boundaries::{initialized_peer, WirePeer};
use super::*;
use serde_json::Value;

#[tokio::test]
async fn tools_list_matches_portable_input_schemas() {
    let (mut peer, task) = initialized_peer(&boot(None, "default")).await;
    let response = peer.request("tools/list", json!({})).await;
    drop(peer);
    task.await.unwrap();

    let schemas: Value = serde_json::from_str(include_str!("mcp_schemas.json")).unwrap();
    let expected = [
        ("get", "get"),
        ("hapi_memory", "hapi_memory"),
        ("hapi_runtime", "status"),
        ("hapi_save", "save"),
        ("hapi_search", "search"),
        ("memory_archive", "lifecycle"),
        ("memory_backfill", "backfill"),
        ("memory_delete", "lifecycle"),
        ("memory_embedding_status", "embedding"),
        ("memory_restore", "lifecycle"),
        ("runtime_info", "status"),
        ("save", "save"),
        ("search", "search"),
        ("status", "status"),
        ("tachi_memory", "hapi_memory"),
        ("tachi_save", "save"),
        ("tachi_search", "search"),
    ];
    let tools = response["result"]["tools"].as_array().expect("tools/list");
    assert_eq!(tools.len(), expected.len());
    for (tool, (name, schema)) in tools.iter().zip(expected) {
        assert_eq!(tool["name"], name);
        assert_eq!(tool["inputSchema"], schemas[schema], "{name}");
    }
}

async fn call(peer: &mut WirePeer, name: &str, arguments: Value) -> Value {
    let response = peer
        .request("tools/call", json!({"name":name,"arguments":arguments}))
        .await;
    let result = &response["result"];
    let text = result["content"][0]["text"].as_str().expect("JSON text");
    assert_eq!(
        result,
        &json!({"content":[{"type":"text","text":text}],"isError":false}),
        "{name}"
    );
    serde_json::from_str(text).unwrap()
}

#[tokio::test]
async fn portable_note_round_trip_matches_wire_responses() {
    // Flat decay keeps the score independent of elapsed time.
    let server = boot(Some(Arc::new(crate::decay::FlatDecayPolicy)), "flat");
    let (mut peer, task) = initialized_peer(&server).await;
    let save = call(
        &mut peer,
        "save",
        json!({"id":"golden","text":"amber telescope","scope":"global"}),
    )
    .await;
    let mut search = call(&mut peer, "search", json!({"query":"telescope"})).await;
    let mut get = call(&mut peer, "get", json!({"id":"golden"})).await;
    let status = call(&mut peer, "status", json!({})).await;
    drop(peer);
    task.await.unwrap();

    assert_eq!(get["timestamp"], get["valid_from"]);
    for (key, marker) in [
        ("timestamp", "<saved>"),
        ("valid_from", "<saved>"),
        ("last_access", "<displayed>"),
    ] {
        let value = &get[key];
        value.as_str().unwrap().parse::<jiff::Timestamp>().unwrap();
        assert_eq!(&search[0]["entry"][key], value);
        search[0]["entry"][key] = json!(marker);
        get[key] = json!(marker);
    }
    let expected: Value = serde_json::from_str(include_str!("mcp_responses.json")).unwrap();
    for (name, actual) in [
        ("save", save),
        ("search", search),
        ("get", get),
        ("status", status),
    ] {
        assert_eq!(actual, expected[name], "{name}");
    }
}
