use super::*;
use crate::tests::{
    create_named_project_db, make_server, make_server_with_project_fixture,
    make_server_with_temp_home,
};
use memcore::MemoryStore;

fn make_entry(id: &str) -> memcore::MemoryEntry {
    let mut entry = crate::tests::make_entry(id);
    entry.text = format!("Distinct evidence for {id}");
    entry
}

fn params(task: &str) -> TachiCompleteParams {
    let mut p = managed_completion_params("");
    p.dispatch_id = None;
    p.task_id = Some(task.into());
    p.task = format!("Verify memory evidence for {task}");
    p.format = Some("full".into());
    p.tests_run = vec!["cargo test".into()];
    p.evidence_refs = vec!["memory:lesson".into()];
    p
}

async fn complete(server: &MemoryServer, p: TachiCompleteParams) -> Value {
    let explicit = p.project.is_some();
    let response = handle_tachi_complete(server, p, explicit).await.unwrap();
    let bundle: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(bundle["recorded"], true, "{bundle}");
    bundle
}

async fn pipeline(server: &MemoryServer, p: TachiCompleteParams) -> Value {
    complete(server, p).await["pipeline"].clone()
}

fn check(store: &MemoryStore, id: &str, expected: i64) {
    let row = store.get_with_options(id, true).unwrap().unwrap();
    assert_eq!(row.last_use_at.is_some(), expected != 0, "{id}");
    assert_eq!(
        (row.access_count, row.recall_count, row.query_diversity),
        (0, 0, 0)
    );
    assert_eq!(row.tier, "raw");
    let count: i64 = store
        .connection()
        .query_row(
            "SELECT count(*) FROM access_history WHERE memory_id=?1 AND event_kind='use'",
            [id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, expected, "{id}");
}

#[tokio::test]
async fn named_project_and_global_citations_are_unique_and_source_bound() {
    let (server, _) = make_server_with_project_fixture("citations");
    let other = create_named_project_db(&server.tachi_home_dir(), "other");
    let mut foreign = MemoryStore::open(other.to_str().unwrap()).unwrap();
    foreign.upsert(&make_entry("lesson")).unwrap();
    server
        .with_named_project_store("citations", |store| {
            for id in ["lesson", "collision"] {
                store.upsert(&make_entry(id)).unwrap();
            }
            let mut shadowed = make_entry("shadowed");
            shadowed.archived = true;
            store.upsert(&shadowed).unwrap();
            Ok(())
        })
        .unwrap();
    let uri = server
        .with_global_store(|store| {
            for id in ["library", "collision", "shadowed"] {
                store.upsert(&make_entry(id)).unwrap();
            }
            let fp = crate::memory_resources::source_fingerprint(
                std::path::Path::new(store.connection().path().unwrap()),
                store.opened_physical_db_identity().unwrap(),
            )
            .unwrap();
            Ok(crate::memory_resources::resource_link_for_entry(
                &fp,
                &store.get("collision").unwrap().unwrap(),
            )
            .unwrap()
            .uri)
        })
        .unwrap();
    let mut p = params("named");
    p.project = Some("citations".into());
    let forged = |id| {
        crate::memory_resources::resource_link_for_entry(&"0".repeat(64), &make_entry(id))
            .unwrap()
            .uri
    };
    p.evidence_refs.insert(0, forged("lesson"));
    p.evidence_refs.extend([
        "Memory_ID: library".into(),
        "memory:shadowed".into(),
        forged("collision"),
        "memory:collision".into(),
        uri.clone(),
        uri,
        "MEMORY:lesson".into(),
        "pattern:lesson".into(),
        "memory:two words".into(),
        "#123".into(),
    ]);
    let result = pipeline(&server, p).await;
    let feedback = &result["memory_use_feedback"];
    assert_eq!(feedback["requested_count"], 4, "{result}");
    assert_eq!(feedback["marked_count"], 3, "{result}");
    assert_eq!(feedback["ineligible_count"], 1);
    assert_eq!(feedback["not_found_count"], 0);
    server
        .with_named_project_store("citations", |store| {
            check(store, "lesson", 1);
            check(store, "collision", 0);
            check(store, "shadowed", 0);
            Ok(())
        })
        .unwrap();
    server
        .with_global_store(|store| {
            check(store, "library", 1);
            check(store, "collision", 1);
            check(store, "shadowed", 0);
            Ok(())
        })
        .unwrap();
    check(&foreign, "lesson", 0);
}

#[tokio::test]
async fn anonymous_retry_on_a_new_eval_path_is_not_another_use() {
    let server = make_server();
    server
        .with_global_store(|store| {
            store.upsert(&make_entry("lesson")).unwrap();
            Ok(())
        })
        .unwrap();
    let anonymous = || {
        let mut p = params("anonymous");
        p.task_id = None;
        p
    };
    let first = complete(&server, anonymous()).await;
    assert_eq!(first["pipeline"]["memory_use_feedback"]["marked_count"], 1);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let retry = complete(&server, anonymous()).await;
    assert_ne!(first["path"], retry["path"]);
    assert_eq!(
        retry["eval_entry"]["near_duplicate_of"],
        first["eval_entry"]["id"]
    );
    assert_eq!(
        retry["eval_entry"]["near_duplicate_merged"], false,
        "{retry}"
    );
    assert_eq!(
        retry["pipeline"]["memory_use_feedback"]["reason"],
        "duplicate_completion_eval"
    );
    // Simulate an unprotected eval using the real merge writer. Production
    // defaults are durable, so the normal handler above won't fold the row.
    let p = anonymous();
    let mut eval =
        build_complete_eval_record(&p, "2026-01-01", "20260101T000000Z", false).mem_params;
    eval.retention_policy = Some("ephemeral".into());
    eval.valid_from = Some("2020-01-01T00:00:00Z".into());
    let save: Value =
        serde_json::from_str(&save_eval_memory(&server, eval).await.unwrap()).unwrap();
    assert_eq!(save["near_duplicate_merged"], true, "{save}");
    let feedback = memory_use_feedback::record(
        &server,
        &p,
        &p.evidence_refs,
        save["id"].as_str().unwrap(),
        &save,
        &Value::Null,
        memory_use_feedback::Verification {
            success: true,
            independent: true,
        },
    );
    assert_eq!(feedback["reason"], "duplicate_completion_eval");
    server
        .with_global_store(|store| {
            check(store, "lesson", 1);
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn eval_self_citation_is_removed_before_replay_classification() {
    let server = make_server();
    let first = complete(&server, params("self")).await;
    let id = first["eval_entry"]["id"].as_str().unwrap();
    let mut p = params("self");
    p.evidence_refs = vec![format!("memory:{id}")];
    let retry = complete(&server, p).await;
    assert_eq!(retry["eval_entry"]["id"], id);
    assert_eq!(
        retry["pipeline"]["memory_use_feedback"],
        "skipped (no memory refs in evidence_refs)"
    );
}

#[tokio::test]
async fn retired_sticky_citation_does_not_abort_ordinary_batch() {
    let server = make_server();
    server
        .with_global_store(|store| {
            for id in ["lesson", "sticky_legacy"] {
                store.upsert(&make_entry(id)).unwrap();
            }
            Ok(())
        })
        .unwrap();
    // Seed a pre-retirement row in the isolated fixture, not via a live writer.
    rusqlite::Connection::open(server.global_db_path_buf())
        .unwrap()
        .execute(
            "UPDATE memories SET path='/sticky/old', category='sticky' WHERE id='sticky_legacy'",
            [],
        )
        .unwrap();
    let mut p = params("legacy");
    p.evidence_refs.push("memory:sticky_legacy".into());
    let result = pipeline(&server, p).await;
    let feedback = &result["memory_use_feedback"];
    assert_eq!(feedback["status"], "saved", "{result}");
    assert_eq!(feedback["marked_count"], 1);
    assert_eq!(feedback["ineligible_count"], 1);
    server
        .with_global_store(|store| {
            check(store, "lesson", 1);
            check(store, "sticky_legacy", 0);
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn eval_and_dispatch_replays_do_not_multiply_use() {
    let (server, _home) = make_server_with_temp_home();
    let did = "20261214T000000Z-use-replay";
    let run = server.tachi_home_dir().join("runs").join(did);
    std::fs::create_dir_all(&run).unwrap();
    std::fs::write(
        run.join("status.json"),
        json!({"dispatch_id":did}).to_string(),
    )
    .unwrap();
    server
        .with_global_store(|store| {
            store.upsert(&make_entry("lesson")).unwrap();
            Ok(())
        })
        .unwrap();
    for (task, reason) in [
        ("first", None),
        ("first", Some("duplicate_completion_eval")),
        ("another", Some("duplicate_dispatch_completion")),
    ] {
        let mut p = params(task);
        p.dispatch_id = Some(did.into());
        let result = pipeline(&server, p).await;
        let feedback = &result["memory_use_feedback"];
        if let Some(reason) = reason {
            assert_eq!(feedback["reason"], reason, "{result}");
        } else {
            assert_eq!(feedback["marked_count"], 1, "{result}");
        }
    }
    server
        .with_global_store(|store| {
            check(store, "lesson", 1);
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn negative_outcomes_and_circular_evidence_do_not_count() {
    let (server, _home) = make_server_with_temp_home();
    server
        .with_global_store(|store| {
            store.upsert(&make_entry("lesson")).unwrap();
            Ok(())
        })
        .unwrap();
    for outcome in ["failure", "partial", "success"] {
        let mut p = params(outcome);
        p.outcome = outcome.into();
        let reason = if outcome == "success" {
            p.tests_run.clear();
            p.diff_present = Some(false);
            "unverified_completion"
        } else {
            "non_success_outcome"
        };
        let result = pipeline(&server, p).await;
        assert_eq!(result["memory_use_feedback"]["reason"], reason, "{result}");
    }
    let mut blank = params("blank");
    blank.tests_run = vec!["   ".into()];
    blank.diff_present = Some(false);
    let result = pipeline(&server, blank).await;
    assert_eq!(
        result["memory_use_feedback"]["reason"],
        "unverified_completion"
    );
    let did = "20261214T000000Z-intercept";
    seed_managed_working_status(&server, did, None);
    let (_receiver, _guard) = server.managed_run_controls.register(did).unwrap();
    let path = server
        .tachi_home_dir()
        .join("runs")
        .join(did)
        .join("status.json");
    let mut status: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    status["completion_predicate"] = json!({"type":"output_matches","pattern":"must_be_present"});
    std::fs::write(path, status.to_string()).unwrap();
    let mut p = params("intercept");
    p.dispatch_id = Some(did.into());
    let result = pipeline(&server, p).await;
    assert_eq!(
        result["completion_predicate"]["resolved_state"],
        "TASK_STATE_FAILED"
    );
    assert_eq!(
        result["memory_use_feedback"]["reason"],
        "non_success_outcome"
    );
    server
        .with_global_store(|store| {
            check(store, "lesson", 0);
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn nonordinary_and_wrong_source_citations_are_not_used() {
    let server = make_server();
    let mut p = params("ineligible");
    p.evidence_refs.clear();
    let ids = ["eval", "archived", "expired", "wiki", "forged"];
    server
        .with_global_store(|store| {
            for id in ids {
                let mut entry = make_entry(id);
                match id {
                    "eval" => entry.path = "/eval/2026/other".into(),
                    "archived" => entry.archived = true,
                    "expired" => entry.valid_until = Some("2001-01-01T00:00:00Z".into()),
                    "wiki" => entry.metadata = json!({"wiki":true}),
                    _ => {}
                }
                store.upsert(&entry).unwrap();
                p.evidence_refs.push(if id == "forged" {
                    crate::memory_resources::resource_link_for_entry(&"0".repeat(64), &entry)
                        .unwrap()
                        .uri
                } else {
                    format!("memory:{id}")
                });
            }
            Ok(())
        })
        .unwrap();
    let result = pipeline(&server, p).await;
    let feedback = &result["memory_use_feedback"];
    assert_eq!(feedback["ineligible_count"], 4, "{result}");
    assert_eq!(feedback["not_found_count"], 1);
    server
        .with_global_store(|store| {
            for id in ids {
                check(store, id, 0);
            }
            Ok(())
        })
        .unwrap();
}
