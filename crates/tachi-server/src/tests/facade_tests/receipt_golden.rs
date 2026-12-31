use super::*;
use crate::tool_params::TachiSaveParams;

const ECHO_SENTINEL: &str = "ZX9-ECHO-SENTINEL";
const MEMORY_SAVE_SENTINEL: &str = "ZX9-MEMORY-SAVE-SENTINEL";

/// `store` is the default receipt's elastic part under the 500-byte budget:
/// the database path yields first and the whole object when that is not
/// enough. Present, it is exact, and `db_path` is there whenever the receipt
/// fits with it. Absent, the receipt could not have afforded even
/// `{"scope":"project","project":…}`.
fn assert_store_target(receipt: &Value, expected_db_path: &str, project: &str, response: &str) {
    let minimal = json!({ "scope": "project", "project": project })
        .to_string()
        .len();
    let mut without = receipt.clone();
    let store = without
        .as_object_mut()
        .expect("receipt object")
        .remove("store");
    let base = without.to_string().len() + ",\"store\":".len();
    let Some(store) = store else {
        assert!(
            base + minimal >= 500,
            "store fits and must be there: {response}"
        );
        return;
    };
    assert!(
        base + minimal < 500,
        "store does not fit and must have yielded: {response}"
    );
    let store = store.as_object().expect("store object");
    assert_eq!(store.get("scope"), Some(&json!("project")));
    assert_eq!(store.get("project"), Some(&json!(project)));
    let present = store.get("db_path").is_some();
    let path = ",\"db_path\":".len()
        + serde_json::to_string(&json!(expected_db_path))
            .unwrap()
            .len();
    assert_eq!(
        present,
        base + minimal + path < 500,
        "db_path yields to the budget only when it must: {response}"
    );
    assert_eq!(store.len(), if present { 3 } else { 2 }, "{response}");
    if let Some(db_path) = store.get("db_path") {
        assert_eq!(db_path, &json!(expected_db_path));
    }
}

fn memory_save_params(text: String, path: &str, format: Option<&str>) -> TachiMemoryParams {
    TachiMemoryParams {
        conversation_scope: None,
        auto_conversation_scope: true,
        multi_evidence_pack: true,
        action: "save".to_string(),
        issue_ref: None,
        format: format.map(str::to_string),
        query: None,
        scope: Some("project".to_string()),
        read_library: None,
        content_scope: None,
        storage_scope: None,
        top_k: 6,
        path_prefix: None,
        file_context: None,
        error_context: None,
        category: Some("decision".to_string()),
        include_archived: false,
        include_training: false,
        enable_rerank: false,
        as_of: None,
        include_superseded: false,
        include_test: false,
        synthesize: false,
        model: None,
        agent_role: None,
        text: Some(text),
        title: None,
        summary: None,
        topic: None,
        keywords: vec!["issue527".to_string()],
        entities: Vec::new(),
        importance: Some(0.7),
        retention_policy: None,
        kind: Some("memory".to_string()),
        path: Some(path.to_string()),
        id: None,
        force: true,
        source: None,
        valid_from: None,
        valid_until: None,
        supersedes: Vec::new(),
        metadata: None,
        files: Vec::new(),
        references: Vec::new(),
        project: None,
        project_explicit: false,
        domain: None,
        compact: false,
        proposal_id: None,
        review_status: None,
        notes: None,
        confirm: false,
        state_filter: None,
        tag_match: None,
        after: None,
        before: None,
        limit: None,
        offset: 0,
    }
}

#[tokio::test]
async fn g3_save_default_omits_echo_sentinel_full_restores_it() {
    let (server, _project_db) = make_server_with_project_fixture("save-receipt-golden");
    let text = format!("Decision with {ECHO_SENTINEL} marker");

    let default_resp = server
        .tachi_save(Parameters(TachiSaveParams {
            text: text.clone(),
            id: None,
            kind: Some("memory".to_string()),
            title: None,
            summary: None,
            path: Some("/scratch/g528".to_string()),
            importance: Some(0.7),
            category: Some("decision".to_string()),
            keywords: vec!["g528".to_string()],
            entities: Vec::new(),
            scope: Some("project".to_string()),
            project: None,
            project_explicit: false,
            domain: None,
            retention_policy: None,
            force: true,
            references: Vec::new(),
            topic: None,
            source: None,
            valid_from: None,
            valid_until: None,
            supersedes: Vec::new(),
            metadata: None,
            files: Vec::new(),
            format: Some("json".to_string()),
        }))
        .await
        .expect("save default");
    assert!(
        !default_resp.contains(ECHO_SENTINEL),
        "default save receipt echoed input: {default_resp}"
    );
    assert!(
        default_resp.len() < 500,
        "save receipt too large: {} bytes",
        default_resp.len()
    );
    let receipt: Value = serde_json::from_str(&default_resp).expect("save receipt JSON");
    assert_eq!(receipt["ok"], json!(true));
    assert!(receipt.get("id").is_some());
    assert!(receipt.get("path").is_some());
    assert!(receipt.get("status").is_some());

    let full_resp = server
        .tachi_save(Parameters(TachiSaveParams {
            text: text.clone(),
            id: None,
            kind: Some("memory".to_string()),
            title: None,
            summary: None,
            path: Some("/scratch/g528-full".to_string()),
            importance: Some(0.7),
            category: Some("decision".to_string()),
            keywords: vec!["g528".to_string()],
            entities: Vec::new(),
            scope: Some("project".to_string()),
            project: None,
            project_explicit: false,
            domain: None,
            retention_policy: None,
            force: true,
            references: Vec::new(),
            topic: None,
            source: None,
            valid_from: None,
            valid_until: None,
            supersedes: Vec::new(),
            metadata: None,
            files: Vec::new(),
            format: Some("full".to_string()),
        }))
        .await
        .expect("save full");
    assert!(
        full_resp.contains(ECHO_SENTINEL),
        "full save should restore echo: {full_resp}"
    );
}

#[tokio::test]
async fn issue527_tachi_memory_save_default_receipt_omits_echo_full_restores_it() {
    let (server, project_db) = make_server_with_project_fixture("memory-save-receipt-golden");
    let expected_db_path = std::fs::canonicalize(&project_db)
        .unwrap_or(project_db)
        .display()
        .to_string();
    let text = format!("Decision routed through tachi_memory save {MEMORY_SAVE_SENTINEL}");

    let default_resp = crate::facade_memory_ops::handle_tachi_memory(
        &server,
        memory_save_params(text.clone(), "/scratch/issue527-memory-save", None),
    )
    .await
    .expect("tachi_memory save default");
    assert!(
        !default_resp.contains(MEMORY_SAVE_SENTINEL),
        "default tachi_memory save receipt echoed input: {default_resp}"
    );
    assert!(
        default_resp.len() < 500,
        "tachi_memory save receipt too large: {} bytes: {default_resp}",
        default_resp.len()
    );
    let receipt: Value = serde_json::from_str(&default_resp).expect("memory save receipt JSON");
    assert_eq!(receipt["ok"], json!(true));
    assert!(receipt.get("id").is_some());
    assert_eq!(receipt["path"], json!("/scratch/issue527-memory-save"));
    assert_store_target(
        &receipt,
        &expected_db_path,
        "memory-save-receipt-golden",
        &default_resp,
    );
    assert!(receipt.get("echo").is_none());

    let mut dup_params = memory_save_params(text.clone(), "/scratch/issue527-memory-save", None);
    dup_params.id = None;
    let dup_resp = crate::facade_memory_ops::handle_tachi_memory(&server, dup_params)
        .await
        .expect("tachi_memory duplicate save");
    let dup_receipt: Value = serde_json::from_str(&dup_resp).expect("duplicate save receipt JSON");
    assert_eq!(dup_receipt["status"], json!("duplicate"));
    assert!(
        dup_resp.len() < 500,
        "tachi_memory duplicate save receipt too large: {} bytes: {dup_resp}",
        dup_resp.len()
    );
    assert_store_target(
        &dup_receipt,
        &expected_db_path,
        "memory-save-receipt-golden",
        &dup_resp,
    );

    let full_resp = crate::facade_memory_ops::handle_tachi_memory(
        &server,
        memory_save_params(text, "/scratch/issue527-memory-save-full", Some("full")),
    )
    .await
    .expect("tachi_memory save full");
    assert!(
        full_resp.contains(MEMORY_SAVE_SENTINEL),
        "format=full tachi_memory save should preserve legacy echo: {full_resp}"
    );
    // Whatever the default receipt yielded, `format=full` carries the path:
    // the computation behind it is checked here even when it does not fit.
    let full: Value = serde_json::from_str(&full_resp).expect("full save receipt JSON");
    assert_eq!(
        full["store"]["db_path"],
        json!(expected_db_path),
        "{full_resp}"
    );
}

/// A duplicate receipt that carries a long path cannot afford even the
/// trimmed store: the default receipt stays within budget by yielding the
/// whole object and keeps everything else.
#[tokio::test]
async fn duplicate_save_with_a_long_path_keeps_its_default_receipt_within_budget() {
    let (server, project_db) = make_server_with_project_fixture("long-path-receipt-golden");
    let expected_db_path = std::fs::canonicalize(&project_db)
        .unwrap_or(project_db)
        .display()
        .to_string();
    let path = format!("/scratch/{}", "p".repeat(212));
    let text = format!("Long path duplicate {MEMORY_SAVE_SENTINEL}");

    let first = crate::facade_memory_ops::handle_tachi_memory(
        &server,
        memory_save_params(text.clone(), &path, None),
    )
    .await
    .expect("tachi_memory save");
    assert!(
        first.len() < 500,
        "tachi_memory save receipt too large: {} bytes: {first}",
        first.len()
    );
    assert_store_target(
        &serde_json::from_str(&first).expect("save receipt JSON"),
        &expected_db_path,
        "long-path-receipt-golden",
        &first,
    );

    let mut dup_params = memory_save_params(text, &path, None);
    dup_params.id = None;
    let dup_resp = crate::facade_memory_ops::handle_tachi_memory(&server, dup_params)
        .await
        .expect("tachi_memory duplicate save");
    assert!(
        dup_resp.len() < 500,
        "tachi_memory duplicate save receipt too large: {} bytes: {dup_resp}",
        dup_resp.len()
    );
    let dup_receipt: Value = serde_json::from_str(&dup_resp).expect("duplicate receipt JSON");
    assert_eq!(dup_receipt["status"], json!("duplicate"));
    assert_eq!(dup_receipt["path"], json!(path));
    assert!(dup_receipt.get("id").is_some(), "{dup_resp}");
    assert!(dup_receipt.get("hint").is_some(), "{dup_resp}");
    assert_store_target(
        &dup_receipt,
        &expected_db_path,
        "long-path-receipt-golden",
        &dup_resp,
    );
}

#[tokio::test]
async fn g5_checkpoint_receipt_default_under_500_bytes() {
    let (server, _project_db) = make_server_with_project_fixture("checkpoint-receipt-golden");
    let resp = crate::facade_memory_ops::handle_tachi_memory(
        &server,
        TachiMemoryParams {
            conversation_scope: None,
            auto_conversation_scope: true,
            multi_evidence_pack: true,
            action: "checkpoint".to_string(),
            issue_ref: None,
            format: Some("json".to_string()),
            query: None,
            scope: Some("project".to_string()),
            read_library: None,
            content_scope: None,
            storage_scope: None,
            top_k: 6,
            path_prefix: None,
            file_context: None,
            error_context: None,
            category: None,
            include_archived: false,
            include_training: false,
            enable_rerank: false,
            as_of: None,
            include_superseded: false,
            include_test: false,
            synthesize: false,
            model: None,
            agent_role: None,
            text: Some("Checkpoint body for g528 budget.".to_string()),
            title: Some("G528 checkpoint".to_string()),
            summary: Some("summary should not echo".to_string()),
            topic: None,
            keywords: Vec::new(),
            entities: Vec::new(),
            importance: None,
            retention_policy: None,
            kind: None,
            path: None,
            id: None,
            force: false,
            source: None,
            valid_from: None,
            valid_until: None,
            supersedes: Vec::new(),
            project: None,
            project_explicit: false,
            domain: Some("engineering".to_string()),
            metadata: None,
            compact: false,
            files: Vec::new(),
            references: Vec::new(),
            proposal_id: None,
            review_status: None,
            notes: None,
            confirm: false,
            state_filter: None,
            tag_match: None,
            after: None,
            before: None,
            limit: None,
            offset: 0,
        },
    )
    .await
    .expect("checkpoint");
    assert!(
        resp.len() < 500,
        "checkpoint receipt too large: {} bytes: {resp}",
        resp.len()
    );
    let receipt: Value = serde_json::from_str(&resp).expect("checkpoint receipt JSON");
    assert_eq!(receipt["ok"], json!(true));
    assert!(!resp.contains("summary should not echo"));
}
